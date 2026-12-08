pub mod agent;
pub mod commands;
pub mod config;
pub mod parcelle;
pub mod store;
pub mod template;
pub mod tmux;

use anyhow::Result;
use clap::{CommandFactory, Parser, Subcommand};
use cli_core::{
    config::resolve_repo_name,
    ui::{
        color_str, exit_on_cli_result, format_config_help_section, AGENT_BLOCKED_SYMBOL,
        AGENT_WAITING_SYMBOL, AGENT_WARNING_SYMBOL, AGENT_WORKING_SYMBOL, RUN_UNREAD_SYMBOL,
    },
};
use commands::{
    cancel::{self, CancelArgs},
    clean::{self, CleanArgs},
    detach::{self, DetachArgs},
    edit::{self, EditArgs},
    enqueue::{self, EnqueueArgs},
    exec::{self, ExecArgs},
    hold::{self, HoldArgs, UnholdArgs},
    inspect::{self, InspectArgs},
    label::{self, LabelArgs},
    list::{self, ListArgs},
    logs::{self, LogsArgs},
    resume::{self, ResumeArgs},
    run::{self, RunArgs},
    send::{self, SendArgs},
    tick::{self, TickArgs},
    wait::{self, WaitArgs},
    ExecutionContext,
};
use config::{discover_config_paths, EffectiveConfig};
use git_core::GitRunner;
use std::{env, ffi::OsString, path::PathBuf};
use store::VignobleStore;

pub const VERSION: &str = cli_core::version::SUITE_VERSION;

fn config_help_section() -> String {
    let cwd = env::current_dir().unwrap_or_default();
    let main_repo_root = GitRunner::new(&cwd, false).main_repo_root().ok();
    let active_paths = discover_config_paths(&cwd, main_repo_root.as_deref());
    format_config_help_section(&active_paths, true)
}

const COMMAND_GROUPS: &[(&str, &[&str])] = &[
    (
        "Task & Queue Management:",
        &[
            "list", "run", "enqueue", "edit", "hold", "unhold", "label", "cancel", "clean",
        ],
    ),
    (
        "Worker & Run Execution:",
        &[
            "logs", "inspect", "resume", "detach", "send", "wait", "tick", "help",
        ],
    ),
];

fn grouped_commands_help() -> String {
    let cmd = <Commands as clap::Subcommand>::augment_subcommands(clap::Command::new("saisonnier"));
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
                    "\n  {:<10} {}{}",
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

fn status_format_and_symbols_help_section() -> String {
    format!(
        "Output format (`saisonnier list`):\n\
         \x20 Active:  <marker> {}  {}  <branch>  [<profile>[:<model>]]  <attachment>  {}\n\
         \x20 Queued:  • {}  {}  [<profile>[:<model>]]  {}\n\
         \x20 Recent:  [<unread>] <badge> {}  <status>  {}  <branch>  (<commits>)  {}\n\n\
         Meaning of the symbols:\n\
         \x20 * {} : worker is actively running\n\
         \x20 * {} : worker is blocked on a question or permission prompt\n\
         \x20 * {} : worker is waiting for user input, or finished with no commits (`no_changes`)\n\
         \x20 * 👀 : terminal client is currently attached to the worker's tmux session\n\
         \x20 * •  : task is queued waiting for a free cep\n\
         \x20 * ⏸  : task is queued on hold (skipped by tick until unheld) or run was paused (`paused`)\n\
         \x20 * {} : queued task was placed on hold after a claim or startup error (clears on `edit` or `unhold`)\n\
         \x20 * {} : finished run is unread (clears after `inspect`, `logs`, or `resume`)\n\
         \x20 * {} : run completed cleanly with new commits (`completed`)\n\
         \x20 * {} : run left uncommitted changes (`dirty`) or terminated unexpectedly (`crashed`)\n\
         \x20 * {} : run exited with an error (`failed`) or was stopped (`cancelled`)",
        color_str("<run-id>", "cyan"),
        color_str("<cep>", "green"),
        color_str("<elapsed>", "grey"),
        color_str("<task-id>", "cyan"),
        color_str("<branch>", "yellow"),
        color_str("<prompt-preview>", "grey"),
        color_str("<run-id>", "cyan"),
        color_str("<cep>", "green"),
        color_str("<duration>", "grey"),
        AGENT_WORKING_SYMBOL,
        AGENT_BLOCKED_SYMBOL,
        AGENT_WAITING_SYMBOL,
        color_str("⚠ [needs fix]", "orange"),
        RUN_UNREAD_SYMBOL,
        color_str("✔", "green"),
        color_str(AGENT_WARNING_SYMBOL, "orange"),
        color_str("✖", "red"),
    )
}

fn colored_after_help() -> String {
    let bin_name = "saisonnier";

    format!(
        "{}\n\n\
         More usage examples:\n\n\
         \x20 # Show queued tasks, active saisonniers, and recent runs\n\
         \x20 {bin_name}\n\
         \x20 {bin_name} --short\n\
         \x20 {bin_name} --watch --short\n\
         \x20 {bin_name} --watch --watch-interval 5\n\
         \x20 {bin_name} --attention\n\
         \x20 {bin_name} --unread\n\
         \x20 {bin_name} --status blocked,waiting,needs-fix\n\n\
         \x20 # Start an interactive session (or detached in background with -d)\n\
         \x20 {bin_name} run [-c <cep|branch|run-id>] \"Add unit tests for auth token refresh\"\n\
         \x20 {bin_name} run -d -b feat/token-tests --profile claude -m opus -f task.md\n\n\
         \x20 # Enqueue a one-shot autonomous task and drain the queue\n\
         \x20 {bin_name} enqueue \"Add unit tests for auth token refresh\"\n\n\
         \x20 # Send a follow-up prompt and wait for the worker to respond or finish\n\
         \x20 {bin_name} send <cep|branch|run-id> \"Now update the integration tests\" --wait\n\
         \x20 {bin_name} wait [<cep|branch|task-or-run-id>...] [-f <filter>] [--first]\n\n\
         \x20 # Edit a queued task in $EDITOR or via flags\n\
         \x20 {bin_name} edit <task-id> -b feat/new-branch\n\n\
         \x20 # Hold queued tasks or pause running workers, then unhold to resume\n\
         \x20 {bin_name} hold [<cep|branch|task-or-run-id>...] [-f <filter>] [--now]\n\
         \x20 {bin_name} unhold [<branch|task-or-run-id>...] [-f <filter>]\n\n\
         \x20 # Follow live logs or inspect a run by cep, branch, or run ID\n\
         \x20 {bin_name} logs -f <cep|branch|run-id>\n\
         \x20 {bin_name} logs --turn 1 <cep|branch|run-id>\n\
         \x20 {bin_name} inspect <cep|branch|run-id>\n\n\
         \x20 # Resume a past run or attach to an active run (auto-selects when omitted)\n\
         \x20 {bin_name} resume [<cep|branch|run-id>] [--detach-holder]\n\
         \x20 {bin_name} attach [<cep|branch|run-id>]\n\
         \x20 {bin_name} detach\n\n\
         \x20 # Cancel queued tasks, stop running workers, or clean finished runs\n\
         \x20 {bin_name} cancel [<cep|branch|task-or-run-id>...] [-f <filter>] [--no-release]\n\
         \x20 {bin_name} clean [<run-id>...] [-a] [--force] [-f <filter>]\n\n\
         {}",
        status_format_and_symbols_help_section(),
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
    name = "saisonnier",
    version = VERSION,
    about = "Run autonomous coding-agent tasks across a pool of cep worktrees",
    help_template = top_level_help_template(),
    after_help = colored_after_help()
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Commands>,

    #[command(flatten)]
    pub list_flags: list::TopLevelListFlags,

    /// Filter tasks and runs by label (e.g. key:value, key:v1,v2, key, -key, -key:v1,v2)
    #[arg(
        short = 'f',
        long = "filter",
        value_name = "FILTER",
        allow_hyphen_values = true
    )]
    pub filter: Vec<String>,

    /// Target local or remote parcelle (by full name, repo short name, host key for the current repository, name prefix, local path, or '[user@]host:path')
    #[arg(short = 'P', long = "parcelle")]
    pub parcelle: Option<String>,

    /// Turn on debug output
    #[arg(long = "debug", env = "SAISONNIER_DEBUG", global = true)]
    pub debug: bool,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Show queued tasks, active saisonniers, and recent runs (default)
    #[command(visible_alias = "status", visible_alias = "ls")]
    List(ListArgs),

    /// Start an interactive saisonnier session in tmux (or one-shot with --print)
    Run(RunArgs),

    /// Enqueue an autonomous task and trigger the worker queue
    #[command(visible_alias = "add")]
    Enqueue(EnqueueArgs),

    /// Edit a queued task's prompt or options ($EDITOR or flags)
    Edit(EditArgs),

    /// Put queued tasks on hold or pause running workers and release their ceps
    #[command(visible_alias = "pause")]
    Hold(HoldArgs),

    /// Release hold on queued tasks and trigger the worker queue
    Unhold(UnholdArgs),

    /// Add, update, or remove key:value labels on a queued task or run receipt
    Label(LabelArgs),

    /// Remove a queued task or stop an active saisonnier and release its cep
    #[command(visible_alias = "stop")]
    Cancel(CancelArgs),

    /// Remove finished run receipts and release held ceps
    #[command(visible_alias = "rm", visible_alias = "prune")]
    Clean(CleanArgs),

    /// View or follow (-f) output logs for an active or past run
    Logs(LogsArgs),

    /// Inspect a queued task or run receipt, prompt, and trailing log output
    Inspect(InspectArgs),

    /// Attach to a running worker or resume a finished run in tmux (follows live logs for active one-shot runs)
    #[command(visible_alias = "attach")]
    Resume(ResumeArgs),

    /// Detach from the current interactive saisonnier tmux session (leaves the worker running)
    Detach(DetachArgs),

    /// Send a prompt to a running session or continue a finished, failed, or paused run
    #[command(visible_alias = "prompt")]
    Send(SendArgs),

    /// Wait for queued tasks or running saisonniers to finish or request input
    Wait(WaitArgs),

    /// Claim available ceps for queued tasks and reconcile crashed sessions
    Tick(TickArgs),
}

impl Commands {
    fn subcommand_name(&self) -> &'static str {
        match self {
            Commands::List(_) => "list",
            Commands::Run(_) => "run",
            Commands::Enqueue(_) => "enqueue",
            Commands::Edit(_) => "edit",
            Commands::Hold(_) => "hold",
            Commands::Unhold(_) => "unhold",
            Commands::Label(_) => "label",
            Commands::Cancel(_) => "cancel",
            Commands::Clean(_) => "clean",
            Commands::Logs(_) => "logs",
            Commands::Inspect(_) => "inspect",
            Commands::Resume(_) => "resume",
            Commands::Detach(_) => "detach",
            Commands::Send(_) => "send",
            Commands::Wait(_) => "wait",
            Commands::Tick(_) => "tick",
        }
    }

    fn parcelle_query(&self) -> Result<Option<String>> {
        Ok(match self {
            Commands::List(a) => a.parcelle.clone(),
            Commands::Run(a) => a.parcelle.clone(),
            Commands::Enqueue(a) => a.parcelle.clone(),
            Commands::Edit(a) => a.parcelle.clone(),
            Commands::Hold(a) => a.parcelle.clone(),
            Commands::Unhold(a) => a.parcelle.clone(),
            Commands::Label(a) => return a.parcelle_query(),
            Commands::Cancel(a) => a.parcelle.clone(),
            Commands::Clean(a) => a.parcelle.clone(),
            Commands::Logs(a) => a.parcelle.clone(),
            Commands::Inspect(a) => a.parcelle.clone(),
            Commands::Resume(a) => a.parcelle.clone(),
            Commands::Detach(_) => None,
            Commands::Send(a) => a.parcelle.clone(),
            Commands::Wait(a) => a.parcelle.clone(),
            Commands::Tick(a) => a.parcelle.clone(),
        })
    }

    fn apply_top_level_parcelle(&mut self, top_parcelle: Option<String>) {
        let Some(p) = top_parcelle.filter(|s| !s.trim().is_empty()) else {
            return;
        };
        match self {
            Commands::List(a) if a.parcelle.is_none() => a.parcelle = Some(p),
            Commands::Run(a) if a.parcelle.is_none() => a.parcelle = Some(p),
            Commands::Enqueue(a) if a.parcelle.is_none() => a.parcelle = Some(p),
            Commands::Edit(a) if a.parcelle.is_none() => a.parcelle = Some(p),
            Commands::Hold(a) if a.parcelle.is_none() => a.parcelle = Some(p),
            Commands::Unhold(a) if a.parcelle.is_none() => a.parcelle = Some(p),
            Commands::Label(a) if a.parcelle.is_none() => a.parcelle = Some(p),
            Commands::Cancel(a) if a.parcelle.is_none() => a.parcelle = Some(p),
            Commands::Clean(a) if a.parcelle.is_none() => a.parcelle = Some(p),
            Commands::Logs(a) if a.parcelle.is_none() => a.parcelle = Some(p),
            Commands::Inspect(a) if a.parcelle.is_none() => a.parcelle = Some(p),
            Commands::Resume(a) if a.parcelle.is_none() => a.parcelle = Some(p),
            Commands::Detach(_) => {}
            Commands::Send(a) if a.parcelle.is_none() => a.parcelle = Some(p),
            Commands::Wait(a) if a.parcelle.is_none() => a.parcelle = Some(p),
            Commands::Tick(a) if a.parcelle.is_none() => a.parcelle = Some(p),
            _ => {}
        }
    }

    fn apply_top_level_filter(&mut self, mut top_filter: Vec<String>) -> Result<()> {
        if top_filter.is_empty() {
            return Ok(());
        }
        let target = match self {
            Commands::List(a) => &mut a.filter,
            Commands::Edit(a) => &mut a.filter,
            Commands::Hold(a) => &mut a.filter,
            Commands::Unhold(a) => &mut a.filter,
            Commands::Label(a) => &mut a.filter,
            Commands::Cancel(a) => &mut a.filter,
            Commands::Clean(a) => &mut a.filter,
            Commands::Wait(a) => &mut a.filter,
            other => {
                anyhow::bail!(
                    "'--filter' cannot be used with 'saisonnier {}'",
                    other.subcommand_name()
                )
            }
        };
        top_filter.append(target);
        *target = top_filter;
        Ok(())
    }

    fn apply_top_level_list_flags(&mut self, top: list::TopLevelListFlags) -> Result<()> {
        let Some(flag_name) = top.first_used_flag() else {
            if let Commands::List(args) = self {
                args.validate()?;
            }
            return Ok(());
        };
        match self {
            Commands::List(args) => {
                args.merge_top_level(top);
                args.validate()
            }
            other => anyhow::bail!(
                "'{}' cannot be used with 'saisonnier {}'",
                flag_name,
                other.subcommand_name()
            ),
        }
    }

    fn clear_parcelle(&mut self) {
        match self {
            Commands::List(a) => a.parcelle = None,
            Commands::Run(a) => a.parcelle = None,
            Commands::Enqueue(a) => a.parcelle = None,
            Commands::Edit(a) => a.parcelle = None,
            Commands::Hold(a) => a.parcelle = None,
            Commands::Unhold(a) => a.parcelle = None,
            Commands::Label(a) => a.clear_parcelle(),
            Commands::Cancel(a) => a.parcelle = None,
            Commands::Clean(a) => a.parcelle = None,
            Commands::Logs(a) => a.parcelle = None,
            Commands::Inspect(a) => a.parcelle = None,
            Commands::Resume(a) => a.parcelle = None,
            Commands::Detach(_) => {}
            Commands::Send(a) => a.parcelle = None,
            Commands::Wait(a) => a.parcelle = None,
            Commands::Tick(a) => a.parcelle = None,
        }
    }

    fn set_parcelle(&mut self, name: String) {
        match self {
            Commands::List(a) => a.parcelle = Some(name),
            Commands::Run(a) => a.parcelle = Some(name),
            Commands::Enqueue(a) => a.parcelle = Some(name),
            Commands::Edit(a) => a.parcelle = Some(name),
            Commands::Hold(a) => a.parcelle = Some(name),
            Commands::Unhold(a) => a.parcelle = Some(name),
            Commands::Label(a) => {
                a.clear_parcelle();
                a.parcelle = Some(name);
            }
            Commands::Cancel(a) => a.parcelle = Some(name),
            Commands::Clean(a) => a.parcelle = Some(name),
            Commands::Logs(a) => a.parcelle = Some(name),
            Commands::Inspect(a) => a.parcelle = Some(name),
            Commands::Resume(a) => a.parcelle = Some(name),
            Commands::Detach(_) => {}
            Commands::Send(a) => a.parcelle = Some(name),
            Commands::Wait(a) => a.parcelle = Some(name),
            Commands::Tick(a) => a.parcelle = Some(name),
        }
    }
}

pub fn build_cli() -> clap::Command {
    Cli::command()
}

fn try_parse_internal_exec(args: &[OsString]) -> Option<(bool, ExecArgs)> {
    let mut debug = false;
    let mut idx = 1;
    while idx < args.len() {
        let s = args[idx].to_str()?;
        if s == "-d" || s == "--debug" {
            debug = true;
            idx += 1;
        } else {
            break;
        }
    }
    if args.get(idx).and_then(|s| s.to_str()) != Some("exec") {
        return None;
    }
    idx += 1;
    let mut inline = false;
    let mut resume = false;
    let mut interactive = false;
    let mut model: Option<String> = None;
    let mut run_id: Option<String> = None;
    while idx < args.len() {
        match args[idx].to_str()? {
            "-d" | "--debug" => debug = true,
            "--inline" => inline = true,
            "--resume" => resume = true,
            "--interactive" => interactive = true,
            "-m" | "--model" => {
                idx += 1;
                let val = args.get(idx)?.to_str()?;
                if val.is_empty() {
                    return None;
                }
                model = Some(val.to_string());
            }
            val if val.starts_with("--model=") => {
                let m = val.strip_prefix("--model=")?;
                if m.is_empty() {
                    return None;
                }
                model = Some(m.to_string());
            }
            val if !val.starts_with('-') && run_id.is_none() => {
                run_id = Some(val.to_string());
            }
            _ => return None,
        }
        idx += 1;
    }
    Some((
        debug,
        ExecArgs {
            run_id: run_id?,
            inline,
            resume,
            interactive,
            model,
        },
    ))
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompleteLabelsArgs {
    pub raw_input: String,
    pub parcelle: Option<String>,
}

fn reassemble_colon_split_parcelle(words: &[&str], idx: &mut usize, mut base: String) -> String {
    while words.get(*idx) == Some(&":") {
        let Some(next) = words.get(*idx + 1).map(|s| s.trim()) else {
            *idx += 1;
            break;
        };
        if next.is_empty() || next.starts_with('-') {
            *idx += 1;
            break;
        }
        base.push(':');
        base.push_str(next);
        *idx += 2;
    }
    base
}

fn consume_context_parcelle_value(words: &[&str], idx: &mut usize) -> Option<String> {
    if words.get(*idx) == Some(&"=") {
        *idx += 1;
    }
    let val = words.get(*idx)?.trim();
    if val.is_empty() || val.starts_with('-') {
        return None;
    }
    *idx += 1;
    Some(reassemble_colon_split_parcelle(words, idx, val.to_string()))
}

pub fn try_parse_internal_complete_labels(args: &[OsString]) -> Option<CompleteLabelsArgs> {
    let (raw_input, mut parcelle, idx) =
        cli_core::parcelle::parse_internal_complete_subcommand(args, "complete-labels")?;

    let context_words: Vec<&str> = args[idx..].iter().filter_map(|a| a.to_str()).collect();
    let mut cw_idx = 0;
    while cw_idx < context_words.len() {
        let tok = context_words[cw_idx];
        if tok == "-P" || tok == "--parcelle" {
            cw_idx += 1;
            if let Some(val) = consume_context_parcelle_value(&context_words, &mut cw_idx) {
                parcelle = Some(val);
            }
        } else if let Some(rest) = tok
            .strip_prefix("--parcelle=")
            .or_else(|| tok.strip_prefix("-P="))
        {
            cw_idx += 1;
            let trimmed = rest.trim();
            if !trimmed.is_empty() {
                parcelle = Some(reassemble_colon_split_parcelle(
                    &context_words,
                    &mut cw_idx,
                    trimmed.to_string(),
                ));
            } else if let Some(val) = consume_context_parcelle_value(&context_words, &mut cw_idx) {
                parcelle = Some(val);
            }
        } else {
            cw_idx += 1;
        }
    }

    Some(CompleteLabelsArgs {
        raw_input,
        parcelle,
    })
}

fn build_local_context(debug: bool) -> Result<ExecutionContext> {
    let cwd = env::current_dir()?;
    ExecutionContext::load(&cwd, None, debug)
}

enum ResolvedParcelleContext {
    Local {
        ctx: ExecutionContext,
        warning: Option<String>,
    },
    Remote {
        resolved_name: String,
        ctx: ExecutionContext,
        warning: Option<String>,
    },
}

fn resolve_parcelle_context(parcelle_query: &str, debug: bool) -> Result<ResolvedParcelleContext> {
    let cwd = env::current_dir()?;
    let git = GitRunner::new(&cwd, debug);
    let main_root = git.main_repo_root().ok();
    let config = EffectiveConfig::load(&cwd, main_root.as_deref())?;
    let expand_ctx = cli_core::config::PathExpandContext::from_env().ok();
    let cwd_repo =
        cli_core::parcelle::cwd_repo_key(&config.parcelles, &cwd, expand_ctx.as_ref(), debug);
    let resolution = cli_core::parcelle::resolve_parcelle_in_repo(
        &config.parcelles,
        parcelle_query,
        Some(&cwd),
        expand_ctx.as_ref(),
        cwd_repo.as_ref(),
    )?;
    let resolved_name = resolution.name.to_string();
    let warning = resolution.warning;
    if resolution.config.is_local() {
        let target_path = PathBuf::from(&resolution.config.path);
        let local_ctx = ExecutionContext::load_with_context(
            &target_path,
            Some(&resolved_name),
            expand_ctx.as_ref(),
            debug,
        )?;
        Ok(ResolvedParcelleContext::Local {
            ctx: local_ctx,
            warning,
        })
    } else {
        let repo_name =
            resolve_repo_name(&cwd, main_root.as_deref()).unwrap_or_else(|| "repo".to_string());
        let store = VignobleStore::from_git_common_dir(&PathBuf::new());
        Ok(ResolvedParcelleContext::Remote {
            resolved_name,
            ctx: ExecutionContext {
                git,
                main_repo_root: main_root.unwrap_or(cwd),
                repo_name,
                store,
                config,
            },
            warning,
        })
    }
}

fn resolve_local_completion_store(parcelle_query: Option<&str>) -> Result<Option<VignobleStore>> {
    if let Some(query) = parcelle_query.map(str::trim).filter(|s| !s.is_empty()) {
        match resolve_parcelle_context(query, false)? {
            ResolvedParcelleContext::Local { ctx, .. } => Ok(Some(ctx.store)),
            ResolvedParcelleContext::Remote { .. } => Ok(None),
        }
    } else {
        Ok(Some(build_local_context(false)?.store))
    }
}

pub fn execute_complete_labels(args: &CompleteLabelsArgs) -> Result<()> {
    let Ok(Some(store)) = resolve_local_completion_store(args.parcelle.as_deref()) else {
        return Ok(());
    };
    let catalog = store.collect_labels()?;
    for candidate in store::complete_label_input(&catalog, &args.raw_input) {
        println!("{candidate}");
    }
    Ok(())
}

impl Cli {
    pub fn into_resolved_command(self) -> Result<(bool, Commands)> {
        let mut command = self
            .command
            .unwrap_or_else(|| Commands::List(ListArgs::default()));
        command.apply_top_level_parcelle(self.parcelle);
        command.apply_top_level_filter(self.filter)?;
        command.apply_top_level_list_flags(self.list_flags)?;
        Ok((self.debug, command))
    }
}

pub fn run(cli: Cli) -> Result<()> {
    let (debug, mut command) = cli.into_resolved_command()?;

    if let Commands::Detach(args) = &command {
        return detach::execute(args);
    }

    let mut ctx = if let Some(parcelle_query) = command.parcelle_query()? {
        match resolve_parcelle_context(&parcelle_query, debug)? {
            ResolvedParcelleContext::Local {
                ctx: local_ctx,
                warning,
            } => {
                if let Some(ref w) = warning {
                    eprintln!("{w}");
                }
                command.clear_parcelle();
                local_ctx
            }
            ResolvedParcelleContext::Remote {
                resolved_name,
                ctx: remote_ctx,
                warning,
            } => {
                if let Some(ref w) = warning {
                    eprintln!("{w}");
                }
                command.set_parcelle(resolved_name);
                remote_ctx
            }
        }
    } else {
        build_local_context(debug)?
    };

    match command {
        Commands::List(args) => list::execute(&ctx, &args),
        Commands::Run(args) => run::execute(&mut ctx, &args),
        Commands::Enqueue(args) => enqueue::execute(&mut ctx, &args),
        Commands::Edit(args) => edit::execute(&ctx, &args),
        Commands::Hold(args) => hold::execute_hold(&ctx, &args),
        Commands::Unhold(args) => hold::execute_unhold(&ctx, &args),
        Commands::Label(args) => label::execute(&ctx, &args),
        Commands::Cancel(args) => cancel::execute(&ctx, &args),
        Commands::Clean(args) => clean::execute(&ctx, &args),
        Commands::Logs(args) => logs::execute(&ctx, &args),
        Commands::Inspect(args) => inspect::execute(&ctx, &args),
        Commands::Resume(args) => resume::execute(&ctx, &args),
        Commands::Detach(args) => detach::execute(&args),
        Commands::Send(args) => send::execute(&mut ctx, &args),
        Commands::Wait(args) => wait::execute(&ctx, &args),
        Commands::Tick(args) => tick::execute(&ctx, &args),
    }
}

pub fn main_from_args<I, T>(args: I) -> !
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let collected: Vec<OsString> = args.into_iter().map(Into::into).collect();
    if let Some((debug, exec_args)) = try_parse_internal_exec(&collected) {
        let res = build_local_context(debug).and_then(|ctx| exec::execute(&ctx, &exec_args));
        exit_on_cli_result(res, debug);
    }
    if let Some(complete_args) = try_parse_internal_complete_labels(&collected) {
        let _ = execute_complete_labels(&complete_args);
        std::process::exit(0);
    }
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
    use std::path::Path;

    fn to_os_args(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    #[test]
    fn test_cli_debug_assert() {
        Cli::command().debug_assert();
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
    fn test_try_parse_internal_exec() {
        let (debug, parsed) =
            try_parse_internal_exec(&to_os_args(&["saisonnier", "exec", "20261128-0001-a1b2c3"]))
                .unwrap();
        assert!(!debug);
        assert!(!parsed.inline);
        assert!(!parsed.interactive);
        assert_eq!(parsed.run_id, "20261128-0001-a1b2c3");

        let (debug, parsed) = try_parse_internal_exec(&to_os_args(&[
            "saisonnier",
            "-d",
            "exec",
            "--inline",
            "20261128-0002-d4e5f6",
        ]))
        .unwrap();
        assert!(debug);
        assert!(parsed.inline);
        assert!(!parsed.resume);
        assert!(!parsed.interactive);
        assert_eq!(parsed.model, None);
        assert_eq!(parsed.run_id, "20261128-0002-d4e5f6");

        let (debug, parsed) = try_parse_internal_exec(&to_os_args(&[
            "saisonnier",
            "exec",
            "--interactive",
            "--model",
            "opus:high",
            "20261128-0005-a1b2c3",
        ]))
        .unwrap();
        assert!(!debug);
        assert!(parsed.interactive);
        assert!(!parsed.resume);
        assert_eq!(parsed.model.as_deref(), Some("opus:high"));
        assert_eq!(parsed.run_id, "20261128-0005-a1b2c3");

        let (debug, parsed) = try_parse_internal_exec(&to_os_args(&[
            "saisonnier",
            "exec",
            "--resume",
            "--model",
            "opus:high",
            "20261128-0003-a1b2c3",
        ]))
        .unwrap();
        assert!(!debug);
        assert!(!parsed.inline);
        assert!(parsed.resume);
        assert_eq!(parsed.model.as_deref(), Some("opus:high"));
        assert_eq!(parsed.run_id, "20261128-0003-a1b2c3");

        let (_, parsed_eq) = try_parse_internal_exec(&to_os_args(&[
            "saisonnier",
            "exec",
            "--resume",
            "--model=sonnet:high",
            "20261128-0004-a1b2c3",
        ]))
        .unwrap();
        assert!(parsed_eq.resume);
        assert_eq!(parsed_eq.model.as_deref(), Some("sonnet:high"));
        assert_eq!(parsed_eq.run_id, "20261128-0004-a1b2c3");

        assert!(try_parse_internal_exec(&to_os_args(&["saisonnier", "list"])).is_none());
        assert!(try_parse_internal_exec(&to_os_args(&["saisonnier", "exec"])).is_none());
        assert!(
            try_parse_internal_exec(&to_os_args(&["saisonnier", "exec", "--model", "r1"]))
                .is_none()
        );
        assert!(
            try_parse_internal_exec(&to_os_args(&["saisonnier", "exec", "--unknown", "r1"]))
                .is_none()
        );
    }

    #[test]
    fn test_cli_resume_and_attach_alias_parse_optional_target() {
        let resume_default = Cli::try_parse_from(["saisonnier", "resume"]).unwrap();
        match resume_default.command {
            Some(Commands::Resume(args)) => assert_eq!(args.run_id, None),
            other => panic!("expected Resume, got {:?}", other),
        }

        let attach_default = Cli::try_parse_from(["saisonnier", "attach"]).unwrap();
        match attach_default.command {
            Some(Commands::Resume(args)) => assert_eq!(args.run_id, None),
            other => panic!("expected Resume via attach alias, got {:?}", other),
        }

        let attach_target = Cli::try_parse_from(["saisonnier", "attach", "syrah"]).unwrap();
        match attach_target.command {
            Some(Commands::Resume(args)) => assert_eq!(args.run_id.as_deref(), Some("syrah")),
            other => panic!("expected Resume via attach alias, got {:?}", other),
        }

        let detach_cmd = Cli::try_parse_from(["saisonnier", "detach"]).unwrap();
        assert!(matches!(detach_cmd.command, Some(Commands::Detach(_))));

        let run_detach = Cli::try_parse_from(["saisonnier", "run", "-d", "Fix login"]).unwrap();
        match run_detach.command {
            Some(Commands::Run(args)) => {
                assert!(args.detach);
                assert!(!args.print);
                assert_eq!(args.prompt_arg.as_deref(), Some("Fix login"));
            }
            other => panic!("expected Run, got {:?}", other),
        }

        let run_empty_prompt = Cli::try_parse_from(["saisonnier", "run"]).unwrap();
        match run_empty_prompt.command {
            Some(Commands::Run(args)) => {
                assert!(!args.detach);
                assert_eq!(args.prompt_arg, None);
            }
            other => panic!("expected Run, got {:?}", other),
        }

        let send_cmd = Cli::try_parse_from([
            "saisonnier",
            "prompt",
            "syrah",
            "Add tests",
            "--wait",
            "--until",
            "waiting",
        ])
        .unwrap();
        match send_cmd.command {
            Some(Commands::Send(args)) => {
                assert_eq!(args.target, "syrah");
                assert_eq!(args.prompt_arg.as_deref(), Some("Add tests"));
                assert!(args.wait);
                assert_eq!(args.until, vec![wait::WaitUntil::Waiting]);
            }
            other => panic!("expected Send via prompt alias, got {:?}", other),
        }

        let wait_cmd = Cli::try_parse_from([
            "saisonnier",
            "wait",
            "syrah",
            "merlot",
            "-f",
            "feature:auth",
            "-l",
            "-env:prod",
            "--until",
            "blocked",
            "--first",
            "--timeout",
            "15",
        ])
        .unwrap();
        match wait_cmd.command {
            Some(Commands::Wait(args)) => {
                assert_eq!(args.targets, vec!["syrah", "merlot"]);
                assert_eq!(args.filter, vec!["feature:auth", "-env:prod"]);
                assert_eq!(args.until, vec![wait::WaitUntil::Blocked]);
                assert!(args.first);
                assert_eq!(args.timeout, Some(15));
            }
            other => panic!("expected Wait, got {:?}", other),
        }

        let wait_alias_cmd = Cli::try_parse_from([
            "saisonnier",
            "wait",
            "--label",
            "feature:stack",
            "--any",
            "--until",
            "finished",
        ])
        .unwrap();
        match wait_alias_cmd.command {
            Some(Commands::Wait(args)) => {
                assert!(args.targets.is_empty());
                assert_eq!(args.filter, vec!["feature:stack"]);
                assert!(args.first);
                assert_eq!(args.until, vec![wait::WaitUntil::Finished]);
            }
            other => panic!("expected Wait, got {:?}", other),
        }

        let rm_filter_cmd = Cli::try_parse_from([
            "saisonnier",
            "rm",
            "-a",
            "--force",
            "-f",
            "feature:auth",
            "-f",
            "-env:prod",
        ])
        .unwrap();
        match rm_filter_cmd.command {
            Some(Commands::Clean(args)) => {
                assert!(args.all);
                assert!(args.force);
                assert!(args.ids.is_empty());
                assert_eq!(args.filter, vec!["feature:auth", "-env:prod"]);
            }
            other => panic!("expected Clean via rm alias, got {:?}", other),
        }

        let cancel_filter_cmd = Cli::try_parse_from([
            "saisonnier",
            "stop",
            "syrah",
            "merlot",
            "-f",
            "feature:auth",
            "-f",
            "-env:prod",
            "--release",
        ])
        .unwrap();
        match cancel_filter_cmd.command {
            Some(Commands::Cancel(args)) => {
                assert_eq!(args.targets, vec!["syrah", "merlot"]);
                assert_eq!(args.filter, vec!["feature:auth", "-env:prod"]);
                assert!(args.release);
                assert!(!args.no_release);
                assert!(!args.no_tick);
            }
            other => panic!("expected Cancel via stop alias, got {:?}", other),
        }

        let cancel_keep_cmd =
            Cli::try_parse_from(["saisonnier", "cancel", "syrah", "--keep-cep", "--no-tick"])
                .unwrap();
        match cancel_keep_cmd.command {
            Some(Commands::Cancel(args)) => {
                assert_eq!(args.targets, vec!["syrah"]);
                assert!(args.no_release);
                assert!(args.no_tick);
            }
            other => panic!("expected Cancel, got {:?}", other),
        }

        assert!(Cli::try_parse_from([
            "saisonnier",
            "cancel",
            "syrah",
            "--no-release",
            "--release"
        ])
        .is_err());

        let edit_filter_cmd = Cli::try_parse_from([
            "saisonnier",
            "edit",
            "-f",
            "feature:auth",
            "-F",
            "prompt.md",
            "-l",
            "+stage:ready",
        ])
        .unwrap();
        match edit_filter_cmd.command {
            Some(Commands::Edit(args)) => {
                assert_eq!(args.id, None);
                assert_eq!(args.filter, vec!["feature:auth"]);
                assert_eq!(args.file.as_deref(), Some(Path::new("prompt.md")));
                assert_eq!(args.label, vec!["+stage:ready"]);
            }
            other => panic!("expected Edit, got {:?}", other),
        }

        let label_filter_cmd = Cli::try_parse_from([
            "saisonnier",
            "label",
            "-f",
            "feature:auth",
            "-f",
            "-env:prod",
            "+stage:ready",
            "-wip",
        ])
        .unwrap();
        match label_filter_cmd.command {
            Some(Commands::Label(args)) => {
                let resolved = args.resolve_args().unwrap();
                assert!(resolved.targets.is_empty());
                assert_eq!(resolved.filters, vec!["feature:auth", "-env:prod"]);
                assert_eq!(resolved.specs, vec!["+stage:ready", "-wip"]);
            }
            other => panic!("expected Label, got {:?}", other),
        }

        let pause_cmd = Cli::try_parse_from([
            "saisonnier",
            "pause",
            "syrah",
            "--immediate",
            "--timeout",
            "10",
            "--no-tick",
            "-f",
            "feature:auth",
        ])
        .unwrap();
        match pause_cmd.command {
            Some(Commands::Hold(args)) => {
                assert_eq!(args.targets, vec!["syrah"]);
                assert!(args.now);
                assert_eq!(args.timeout, 10);
                assert!(args.no_tick);
                assert_eq!(args.filter, vec!["feature:auth"]);
            }
            other => panic!("expected Hold via pause alias, got {:?}", other),
        }
        assert_eq!(HoldArgs::default().timeout, 30);

        let logs_turn_cmd =
            Cli::try_parse_from(["saisonnier", "logs", "-t", "2", "-f", "syrah"]).unwrap();
        match logs_turn_cmd.command {
            Some(Commands::Logs(args)) => {
                assert_eq!(args.run_id, "syrah");
                assert_eq!(args.turn.as_deref(), Some("2"));
                assert!(args.follow);
            }
            other => panic!("expected Logs, got {:?}", other),
        }
    }

    #[test]
    fn test_all_subcommands_accept_short_parcelle_flag() {
        let cases: &[&[&str]] = &[
            &["saisonnier", "list", "-P", "web-ui"],
            &["saisonnier", "run", "-P", "web-ui", "Prompt"],
            &["saisonnier", "enqueue", "-P", "web-ui", "Prompt"],
            &["saisonnier", "edit", "-P", "web-ui", "task-1"],
            &["saisonnier", "hold", "-P", "web-ui", "task-1"],
            &["saisonnier", "unhold", "-P", "web-ui", "task-1"],
            &["saisonnier", "label", "-P", "web-ui", "task-1", "+a:b"],
            &["saisonnier", "label", "task-1", "+a:b", "-P", "web-ui"],
            &["saisonnier", "label", "task-1", "+a:b", "-P=web-ui"],
            &["saisonnier", "cancel", "-P", "web-ui", "task-1"],
            &["saisonnier", "clean", "-P", "web-ui"],
            &["saisonnier", "logs", "-P", "web-ui", "run-1"],
            &["saisonnier", "inspect", "-P", "web-ui", "run-1"],
            &["saisonnier", "resume", "-P", "web-ui", "run-1"],
            &["saisonnier", "send", "-P", "web-ui", "syrah", "Prompt"],
            &["saisonnier", "wait", "-P", "web-ui", "syrah"],
            &["saisonnier", "tick", "-P", "web-ui"],
        ];

        for argv in cases {
            let cli = Cli::try_parse_from(*argv)
                .unwrap_or_else(|e| panic!("failed to parse {:?}: {}", argv, e));
            let mut cmd = cli.command.expect("subcommand");
            assert_eq!(
                cmd.parcelle_query().unwrap().as_deref(),
                Some("web-ui"),
                "expected parcelle 'web-ui' for {:?}",
                argv
            );
            cmd.set_parcelle("devbox/web-ui".to_string());
            assert_eq!(
                cmd.parcelle_query().unwrap().as_deref(),
                Some("devbox/web-ui"),
                "expected rewritten parcelle 'devbox/web-ui' for {:?}",
                argv
            );
            cmd.clear_parcelle();
            assert_eq!(
                cmd.parcelle_query().unwrap(),
                None,
                "expected cleared parcelle for {:?}",
                argv
            );
        }
    }

    #[test]
    fn test_try_parse_internal_complete_labels() {
        assert_eq!(
            try_parse_internal_complete_labels(&to_os_args(&["saisonnier", "complete-labels"])),
            Some(CompleteLabelsArgs {
                raw_input: String::new(),
                parcelle: None,
            })
        );

        assert_eq!(
            try_parse_internal_complete_labels(&to_os_args(&[
                "saisonnier",
                "complete-labels",
                "--",
                ""
            ])),
            Some(CompleteLabelsArgs {
                raw_input: String::new(),
                parcelle: None,
            })
        );

        assert_eq!(
            try_parse_internal_complete_labels(&to_os_args(&[
                "saisonnier",
                "complete-labels",
                "--",
                "-fea"
            ])),
            Some(CompleteLabelsArgs {
                raw_input: "-fea".to_string(),
                parcelle: None,
            })
        );

        assert_eq!(
            try_parse_internal_complete_labels(&to_os_args(&[
                "saisonnier",
                "complete-labels",
                "--",
                "--",
                "saisonnier",
                "list",
                "-P",
                "web-ui"
            ])),
            Some(CompleteLabelsArgs {
                raw_input: "--".to_string(),
                parcelle: Some("web-ui".to_string()),
            })
        );

        assert_eq!(
            try_parse_internal_complete_labels(&to_os_args(&[
                "saisonnier",
                "-P",
                "top-parcelle",
                "complete-labels",
                "feature:a"
            ])),
            Some(CompleteLabelsArgs {
                raw_input: "feature:a".to_string(),
                parcelle: Some("top-parcelle".to_string()),
            })
        );

        assert_eq!(
            try_parse_internal_complete_labels(&to_os_args(&[
                "saisonnier",
                "complete-labels",
                "--",
                "feature:",
                "saisonnier",
                "list",
                "--parcelle",
                "=",
                "web-ui",
                "-f",
                "feature:"
            ])),
            Some(CompleteLabelsArgs {
                raw_input: "feature:".to_string(),
                parcelle: Some("web-ui".to_string()),
            })
        );

        assert_eq!(
            try_parse_internal_complete_labels(&to_os_args(&[
                "saisonnier",
                "complete-labels",
                "--",
                "+fea",
                "saisonnier",
                "-P",
                "=",
                "user@devbox",
                ":",
                "repos/web-ui",
                "label",
                "+fea"
            ])),
            Some(CompleteLabelsArgs {
                raw_input: "+fea".to_string(),
                parcelle: Some("user@devbox:repos/web-ui".to_string()),
            })
        );

        assert_eq!(
            try_parse_internal_complete_labels(&to_os_args(&[
                "saisonnier",
                "complete-labels",
                "--",
                "fea",
                "saisonnier",
                "wait",
                "--parcelle=devbox/api",
                "-l",
                "fea"
            ])),
            Some(CompleteLabelsArgs {
                raw_input: "fea".to_string(),
                parcelle: Some("devbox/api".to_string()),
            })
        );

        assert_eq!(
            try_parse_internal_complete_labels(&to_os_args(&[
                "vignoble",
                "complete-labels",
                "--",
                "feature:a",
                "vignoble",
                "list",
                "-f",
                "feature:a"
            ])),
            Some(CompleteLabelsArgs {
                raw_input: "feature:a".to_string(),
                parcelle: None,
            })
        );

        assert!(try_parse_internal_complete_labels(&to_os_args(&["saisonnier", "list"])).is_none());
        assert!(try_parse_internal_complete_labels(&to_os_args(&["saisonnier"])).is_none());
    }

    #[test]
    fn test_list_flags_conflicts_top_level_forwarding_and_non_list_rejection() {
        let error_cases: &[&[&str]] = &[
            &["saisonnier", "list", "--watch", "--json"],
            &["saisonnier", "list", "-w", "--json"],
            &["saisonnier", "list", "--watch-interval", "5", "--json"],
            &["saisonnier", "list", "--short", "--json"],
            &["saisonnier", "list", "-s", "--json"],
            &["saisonnier", "list", "--held", "--status", "held"],
            &["saisonnier", "list", "--ready", "--attention"],
            &["saisonnier", "list", "--held", "--unread"],
            &["saisonnier", "list", "--watch-interval", "0"],
            &["saisonnier", "--watch-interval", "0"],
            &["saisonnier", "-w", "list", "--json"],
            &["saisonnier", "--watch-interval", "5", "list", "--json"],
            &["saisonnier", "-s", "list", "--json"],
            &["saisonnier", "--attention", "list", "--held"],
            &["saisonnier", "--unread", "list", "--ready"],
            &["saisonnier", "--status", "failed", "list", "--held"],
            &["saisonnier", "-w", "run", "Prompt"],
            &["saisonnier", "run", "-w", "Prompt"],
            &["saisonnier", "--unread", "clean"],
            &["saisonnier", "clean", "--unread"],
            &["saisonnier", "-s", "cancel", "syrah"],
            &["saisonnier", "--attention", "logs", "syrah"],
            &["saisonnier", "--status", "running", "tick"],
            &["saisonnier", "--watch-interval", "5", "wait"],
        ];
        for argv in error_cases {
            let res = Cli::try_parse_from(*argv)
                .map_err(anyhow::Error::from)
                .and_then(|cli| cli.into_resolved_command());
            assert!(res.is_err(), "expected error for {argv:?}, got {res:?}");
        }

        let (_, cmd) = Cli::try_parse_from([
            "saisonnier",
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
            "-P",
            "devbox/web-ui",
        ])
        .unwrap()
        .into_resolved_command()
        .unwrap();
        let Commands::List(args) = cmd else {
            panic!("expected Commands::List");
        };
        assert!(args.short && args.watch && args.attention && args.unread);
        assert_eq!(args.watch_interval, Some(4));
        assert_eq!(
            args.status,
            vec![list::StatusFilter::Blocked, list::StatusFilter::NeedsFix]
        );
        assert_eq!(args.filter, vec!["feature:auth"]);
        assert_eq!(args.parcelle.as_deref(), Some("devbox/web-ui"));

        let (_, ls_cmd) =
            Cli::try_parse_from(["saisonnier", "ls", "--attention", "--status", "no-changes"])
                .unwrap()
                .into_resolved_command()
                .unwrap();
        let Commands::List(ls_args) = ls_cmd else {
            panic!("expected Commands::List via ls alias");
        };
        assert!(ls_args.attention);
        assert_eq!(ls_args.status, vec![list::StatusFilter::NoChanges]);
    }
}
