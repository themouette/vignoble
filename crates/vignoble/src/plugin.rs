use anyhow::{bail, Context, Result};
use clap::Subcommand;
use cli_core::{
    config::{atomic_write_file, PathExpandContext},
    ui::{
        color_str, AGENT_BLOCKED_SYMBOL, AGENT_WAITING_SYMBOL, AGENT_WORKING_SYMBOL,
        GREEN_TICK_SYMBOL, RED_CROSS_SYMBOL, RUN_UNREAD_SYMBOL,
    },
};
use dialoguer::{console::Term, theme::ColorfulTheme, MultiSelect, Select};
use saisonnier::config::{
    global_config_file_path, persist_default_profile, preselect_default_profile_index,
    EffectiveConfig, JsonPatchOp, JsonPatchSpec, PluginConfig, ProfileConfig, TomlPatchOp,
    TomlPatchSpec,
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::IsTerminal,
    path::{Path, PathBuf},
};
use toml_edit::{ArrayOfTables, DocumentMut, Item, Table, Value as TomlValue};

#[derive(Subcommand, Debug, Clone)]
pub enum PluginCommand {
    /// Install vignoble skill and activity hooks for coding agents (interactive picker when omitted)
    Install {
        /// Agent names (e.g. pi, claude, codex, opencode, vibe) or all (omit for interactive picker)
        agents: Vec<String>,

        /// Target coding agent
        #[arg(long)]
        agent: Option<String>,
    },
    /// Upgrade already-installed agent plugins and skills to match the current version
    Upgrade,
    /// Remove vignoble skill and activity hooks from coding agents (interactive picker when omitted)
    Uninstall {
        /// Agent names (e.g. pi, claude, codex, opencode, vibe) or all (omit for interactive picker)
        agents: Vec<String>,

        /// Target coding agent
        #[arg(long)]
        agent: Option<String>,
    },
    /// Show installation status for each supported coding agent
    Status,
}

pub fn plugin_capable_profiles(
    profiles: &BTreeMap<String, ProfileConfig>,
) -> Vec<(&str, &ProfileConfig, &PluginConfig)> {
    profiles
        .iter()
        .filter_map(|(slug, profile)| {
            profile
                .plugin
                .as_ref()
                .filter(|p| p.is_configured())
                .map(|plugin| (slug.as_str(), profile, plugin))
        })
        .collect()
}

pub fn parse_agent_args(
    agents: &[String],
    flag_agent: Option<&str>,
    profiles: &BTreeMap<String, ProfileConfig>,
) -> Result<Vec<String>> {
    let available: Vec<&str> = plugin_capable_profiles(profiles)
        .into_iter()
        .map(|(slug, _, _)| slug)
        .collect();

    let mut resolved: Vec<String> = Vec::new();
    let mut push_unique = |slug: &str| {
        if !resolved.iter().any(|s| s == slug) {
            resolved.push(slug.to_string());
        }
    };

    let resolve_one = |raw: &str, push: &mut dyn FnMut(&str)| -> Result<()> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        if trimmed.eq_ignore_ascii_case("all") {
            for &slug in &available {
                push(slug);
            }
            return Ok(());
        }
        if let Some(&matched) = available
            .iter()
            .find(|&&slug| slug.eq_ignore_ascii_case(trimmed))
        {
            push(matched);
            return Ok(());
        }
        let valid: Vec<&str> = available
            .iter()
            .copied()
            .chain(std::iter::once("all"))
            .collect();
        bail!(
            "Unknown agent '{}'. Valid agents: {}",
            trimmed,
            valid.join(", ")
        );
    };

    if let Some(target) = flag_agent {
        resolve_one(target, &mut push_unique)?;
    }

    for arg in agents {
        resolve_one(arg, &mut push_unique)?;
    }

    Ok(resolved)
}

fn resolve_agents_or_pick(
    agents: &[String],
    flag_agent: Option<&str>,
    profiles: &BTreeMap<String, ProfileConfig>,
    expand_ctx: &PathExpandContext,
    prompt: &str,
    subcommand_usage: &str,
) -> Result<Vec<String>> {
    let parsed = parse_agent_args(agents, flag_agent, profiles)?;
    if !parsed.is_empty() {
        return Ok(parsed);
    }

    if !std::io::stdin().is_terminal() {
        bail!(
            "No agents specified. Run interactively or pass agent names: {}",
            subcommand_usage
        );
    }

    show_agent_picker(profiles, expand_ctx, prompt)
}

fn show_agent_picker(
    profiles: &BTreeMap<String, ProfileConfig>,
    expand_ctx: &PathExpandContext,
    prompt: &str,
) -> Result<Vec<String>> {
    let available = plugin_capable_profiles(profiles);
    if available.is_empty() {
        bail!("No plugin-capable agent profiles configured.");
    }

    let items: Vec<String> = available
        .iter()
        .map(|(slug, profile, _)| {
            let name = profile.display_name(slug);
            if is_agent_installed(slug, profiles, expand_ctx) {
                format!("{} (installed)", name)
            } else {
                name.to_string()
            }
        })
        .collect();

    let defaults: Vec<bool> = available
        .iter()
        .map(|(slug, _, _)| is_agent_installed(slug, profiles, expand_ctx))
        .collect();

    let selections = MultiSelect::with_theme(&ColorfulTheme::default())
        .with_prompt(prompt)
        .items(&items)
        .defaults(&defaults)
        .interact_on_opt(&Term::stderr())
        .context("Failed to display agent selection menu")?;

    match selections {
        Some(idxs) if !idxs.is_empty() => Ok(idxs
            .into_iter()
            .map(|i| available[i].0.to_string())
            .collect()),
        _ => {
            eprintln!("No agents selected.");
            Ok(Vec::new())
        }
    }
}

pub fn render_skill_md(version: &str) -> String {
    format!(
        r#"---
name: vignoble
description: "Load before running any git worktree command or whenever you need a separate or isolated checkout of a branch or PR. Do not run git worktree add, remove, or prune directly. Use cep instead. Also use to inspect branch stages or clean merged branches (sarment), run or queue autonomous agent tasks (saisonnier), or manage local and remote parcelles (vignoble)."
version: {version}
---

# Vignoble Git Workflow Suite (`vignoble`, `cep`, `sarment`, and `saisonnier`)

## Worktree Pool Management (`cep`)

`cep` manages a pool of long-living, reusable git worktrees named after French grape varieties (`merlot`, `syrah`, `pinot`, `gamay`, `chenin`, `chardonnay`, etc.). Do **not** run `git worktree add`, `git worktree remove`, or `git worktree prune` directly. For an isolated branch or PR checkout, borrow a pooled worktree with `cep claim -b <branch> [--base <ref>] -m "<reason>" --create --print-path` and return it to the pool with `cep release <target>` when finished (use `cep create` only to grow the pool and `cep rm` only to permanently remove a pooled worktree).

- **List worktrees:** `cep` or `cep list [-P <parcelle>]` (shows `@` current worktree, checked-out branch or `(detached)`, lock state, and `{working}` / `{blocked}` / `{waiting}` agent status).
- **Create a pooled worktree:** `cep create [name] [-P <parcelle>]` (defaults to detached `HEAD` and a random grape variety name).
- **Claim an available worktree for exclusive work:** `cep claim [target] [-P <parcelle>] -b <branch> [--base <ref>] -m "<reason>" [--create] [--print-path]` (`target` also accepts `<parcelle>[:<cep>]` or explicit `main` / `<main_short_name>` when unlocked and clean; `--print-path` prints only the claimed worktree path to stdout for scripting and non-interactive agent calls).
- **Navigate to a worktree or parcelle:** `cep cd [target] [-P <parcelle>]` (`target` accepts a short name, branch, path, `-`, `main`, or `<parcelle>[:<cep>]`).
- **Detach HEAD while keeping claim lock:** `cep detach [target] [-P <parcelle>]` (`target` also accepts `<parcelle>:<cep>`).
- **Release worktree back to the pool:** `cep release [target] [-P <parcelle>] [--no-tick]` (detaches `HEAD`, unlocks the worktree—including `.git/vignoble/main.locked` when the main worktree is claimed—and triggers `saisonnier tick` unless `--no-tick` or `--keep-branch` is passed; `target` also accepts `<parcelle>:<cep>`).
- **View or toggle main worktree pool fallback:** `cep main [--enable | --disable] [-P <parcelle>]` (reads or sets `cep.use-main-worktree` in `<git-common-dir>/config`; when enabled, `cep claim` and `saisonnier` fall back to the `main` checkout after free linked `cep` worktrees when `main` is unlocked, clean, and has no live agent marker—dead agent markers tracked via `cep.state.<name>.pid` are cleared automatically—and `cep list` / `vignoble list` display `(main, pooled)`).
- **Remove one or more worktrees:** `cep rm [-P <parcelle>] <target>...` (pass `-f` to force-remove claimed or dirty worktrees; `target` also accepts `<parcelle>:<cep>`).
- **Target resolution precedence:** `1. <parcelle>[:<cep>]` > `2. short name` > `3. checked-out branch` > `4. filesystem path` (`<parcelle>` resolves across exact name, unique repository suffix, host key `<host>` / `host_alias` for the current repository, unique name prefix, `[user@]host:path`, and local path).
- **Managed `saisonnier` sessions (`VIGNOBLE_SAISONNIER=1`):** When `VIGNOBLE_SAISONNIER=1` is set in the environment, do **not** run `cep claim`, `cep detach`, `cep release`, or `cep main --enable|--disable`—and do **not** bypass this restriction with raw `git worktree add/remove/prune`, `cep create`, or `cep rm`. `saisonnier` manages the worktree lifecycle automatically; stay in the assigned worktree (use read-only `git show` / `git diff` to inspect other refs, or `saisonnier enqueue` for separate branch work).

## Branch Stage Status and Pruning (`sarment`)

- **Show branch progression across stages (`dev`, `staging`, `preprod`, `prod`):** `sarment` (or `sarment -u` to skip fetch).
- **List branches in a stage:** `sarment list <stage>`
- **Delete merged local branches in a stage (skips branches checked out in any worktree):** `sarment clean <stage>`
- **Delete one or more local branches by name (skips branches checked out in any worktree):** `sarment rm <branch>...` (pass `-f` to force-delete unmerged branches).

## Autonomous Task Queue & Workers (`saisonnier`)

- **Show queued tasks, active workers, and recent runs:** `saisonnier [-w|--watch] [--watch-interval <secs>] [-s|--short] [--attention] [-u|--unread] [--status <status[,status...]>] [-f <label-filter>]` (or `saisonnier list [-w|--watch] [--watch-interval <secs>] [-s|--short] [--attention] [-u|--unread] [--status <status[,status...]>] [-n|--limit <N> | -a|--all] [-f <label-filter>] [--held | --ready] [--json]`; aliases: `saisonnier ls`, `saisonnier status`; `--status` accepts `running`, `working`, `blocked`, `waiting`, `paused`, `completed`, `no_changes` / `no-changes`, `dirty`, `failed`, `crashed`, `cancelled` / `canceled`, `queued`, `ready`, `held` / `hold`, and `needs_fix` / `needs-fix` / `error`; `--attention` / `--needs-attention` shows items needing user input or action, `-u` / `--unread` shows unread finished runs, `-s` / `--short` renders a compact priority-ordered summary without IDs or idle worktrees, and `-w` / `--watch` refreshes in-place until `Ctrl+C`; repeated `-f` flags combine with AND, comma-separated values `-f key:v1,v2` match any value with OR, and `-f -key:v1,v2` excludes any matching value; groups same-branch continuations into one session with `(N turns)` and attaches queued/held follow-up tasks under their parent session; marks unread runs with `{unread}`, held tasks with `⏸` or `⚠ [needs fix]`, and zero-commit runs with `{waiting}` `no_changes`).
- **Start an interactive session in a pooled worktree:** `saisonnier run [-d] [-c|--continue-from <cep|branch|run-id>] [-b <branch>] [--base <ref>] [--profile <name>] [-m <model>] [-l <key:v1,v2>] [-H|--hold] ["<prompt>"]` (pass `--print` for one-shot autonomous mode; `--continue-from` reopens the parent session in place as a new turn when continuing on the same branch, or forks a new session ID seeded from the parent conversation when `-b <new-branch>` targets a different branch).
- **Enqueue a task onto the pool:** `saisonnier enqueue [-c|--continue-from <cep|branch|run-id>] [-b <branch>] [--base <ref>] [--profile <name>] [-m <model>] [-l <key:v1,v2>] [-H|--hold] "<prompt>"` (or `-f <file>`; same-branch `-c` reopens the target session in place as a new turn, whereas `-c <target> -b <new-branch>` forks a new session).
- **Hold queued tasks or pause active workers (and unhold to resume):** `saisonnier hold [<cep|branch|task-or-run-id>...] [-f <label-filter>] [--now] [--timeout <secs>] [--no-tick]` (alias: `saisonnier pause`; snapshots uncommitted changes to `refs/vignoble/paused/<run_id>`, releases the `cep` worktree, and attaches a held continuation task to the session) and `saisonnier unhold [<branch|task-or-run-id>...] [-f <label-filter>] [--no-tick]`.
- **Send a prompt to an active session or continue a finished/failed/paused run:** `saisonnier send [-w] [--until <blocked|waiting|finished>] <cep|branch|run-id> "<prompt>"` (alias: `saisonnier prompt`; records a new turn and injects into a live `tmux` session when waiting for input, refuses mid-turn when the worker is actively working `{working}`, or attaches and ticks a `continue_from` follow-up turn on the existing session when the target run is `paused`, `dirty`, `failed`, `crashed`, `no_changes`, or `completed`).
- **Wait for queued tasks or active workers to request input or finish:** `saisonnier wait [-f|-l <label-filter>] [--until <blocked|waiting|finished>] [--first] [--timeout <secs>] [--json] [<cep|branch|task-or-run-id>...]` (polls queued/on-hold tasks—including attached same-session follow-ups when targeting a stopped session—until popped into runs, wakes immediately on `{blocked}`/`{waiting}`, and waits for all matched tasks/runs to finish by default or the first when `--first` / `--any` is passed).
- **Edit a queued task or run:** `saisonnier edit [<task-id>] [-f <label-filter>]` (`$EDITOR` or `-t` / `-p` / `-F` / `-b` / `--base` / `--profile` / `-m` / `-l` / `--hold` / `--unhold`).
- **Add, update, or remove labels on tasks or runs:** `saisonnier label [<cep|branch|task-or-run-id>...] [-f <label-filter>] <spec>...` (supports `key:v1,v2`, `+key:v1,v2`, `-key:v1,v2`, `-key`).
- **View or follow logs:** `saisonnier logs [-f] [-t|--turn <N|turn-id>] [-n <lines>] [--raw] <cep|branch|run-id>` (shows the session conversation log by default or scopes output to a specific 1-based turn index or `turn_id` prefix with `-t` / `--turn`).
- **Inspect a task or run receipt:** `saisonnier inspect <cep|branch|task-or-run-id>` (shows cumulative session commits, any attached pending follow-up task, and a chronological `Turns (N)` breakdown with per-turn status, duration, commit range, location, and prompt preview).
- **Resume a past run or attach to an active run:** `saisonnier resume [-m <model>] [-b <branch>] [--recreate-branch] [--detach-holder] [--detach] [--inline] [<cep|branch|run-id>]` (alias: `saisonnier attach`, recreates missing local branches at `end_sha` and detaches clean unlocked linked `cep` holders by default, attaches to the live `tmux` TUI on interactive or resumed runs—configured with `extended-keys on`, `set-clipboard on`, `allow-passthrough on`, and `PI_CLIPBOARD_OSC52=1` for `pi`—and streams live `logs -f` output on active one-shot `enqueue` / `run -p` runs)
- **Detach from an attached saisonnier tmux session (keep running):** `/detach`, `Ctrl-\`, or `saisonnier detach`
- **Cancel queued tasks or active workers:** `saisonnier cancel [<cep|branch|task-or-run-id>...] [-f <label-filter>] [--no-release] [--no-tick]` (alias: `saisonnier stop`; snapshots uncommitted changes to `refs/vignoble/paused/<run_id>` and releases the `cep` worktree by default, or keeps the `cep` claimed with `--no-release` / `--keep-cep`)
- **Clean finished run receipts and release held ceps:** `saisonnier clean [<run-id>...] [-a|--all] [--force] [-f <label-filter>]` (aliases: `saisonnier rm`, `saisonnier prune`; `clean --all` skips runs with unapplied stashed changes at `refs/vignoble/paused/<run_id>` unless `--force` is passed)
- **Lifecycle hooks (`[saisonnier.hooks]`):** Configure `pre_run`, `on_completed`, `on_failed`, and `post_run` commands in `.vignoble.toml` or `~/.config/vignoble/config.toml` (with `SAISONNIER_HOOK`, `SAISONNIER_RUN_ID`, `SAISONNIER_TASK_ID`, `SAISONNIER_STATUS`, `SAISONNIER_CEP`, `SAISONNIER_WORKTREE_PATH`, `SAISONNIER_BRANCH`, `SAISONNIER_BASE`, `SAISONNIER_START_SHA`, `SAISONNIER_END_SHA`, `SAISONNIER_EXIT_CODE`, `SAISONNIER_LABELS`, `SAISONNIER_PROMPT_FILE`, `SAISONNIER_SESSION_PATH`, `SAISONNIER_SESSION_ID`, `SAISONNIER_LOG_PATH`, and `{{...}}` placeholders).
- **Main worktree fallback (`cep.use-main-worktree`):** Run `cep main --enable` (or `git config cep.use-main-worktree true`) to let `cep claim` and `saisonnier` claim the main repository checkout (via `<git-common-dir>/vignoble/main.locked`) after all free linked `cep` worktrees are in use, when the main checkout is unlocked, clean, and has no active agent marker.
- **Target another local or remote parcelle:** Pass `-P <parcelle>` (or `--parcelle <parcelle>`) on any `saisonnier` subcommand (`-P <host>` picks the parcelle on that host for the current repository and warns on stderr if a single-parcelle host holds another repository; local parcelles execute in-process with isolated config, and remote parcelles relay over SSH).

### Stacked Task Chains & In-Flight Splicing (`saisonnier`)

- **Queue a dependent branch stack (`--hold`, `--base <prev-branch>`, `-l feature:<stack> -l step:<n>`):** Launch Step 1 immediately and stage downstream steps on hold with `--base <prev-branch>` and stack/step labels:
  ```bash
  saisonnier enqueue -b feat/auth-1 --base origin/main -l feature:auth -l step:1 "1. Add auth schema"
  saisonnier enqueue --hold -b feat/auth-2 --base feat/auth-1 -l feature:auth -l step:2 -l depends-on:feat/auth-1 "2. Implement token service"
  saisonnier enqueue --hold -b feat/auth-3 --base feat/auth-2 -l feature:auth -l step:3 -l depends-on:feat/auth-2 "3. Wire HTTP handlers"
  ```
- **Unhold the next step manually or via `hooks.on_completed`:** Release the next step with `saisonnier unhold --filter feature:<stack> --filter step:<n>` (or `-f depends-on:<prev-branch>`), or automate progression in `[saisonnier.hooks]` `on_completed` (passing `--no-tick` because `saisonnier` runs `tick` right after hooks finish):
  ```toml
  [saisonnier.hooks]
  on_completed = 'saisonnier unhold --no-tick --filter "depends-on:$SAISONNIER_BRANCH" || true'
  ```
- **Splice new follow-up steps in-flight with `saisonnier edit`:** Insert an intermediate step (`feat/auth-1b`) ahead of a held downstream step (`feat/auth-2`) without cancelling the queue by retargeting downstream `--base` and labels with `saisonnier edit`:
  ```bash
  saisonnier edit -f feature:auth -f step:3 -l -step:3 -l +step:4
  saisonnier edit -f feature:auth -f step:2 --base feat/auth-1b -l -step:2 -l +step:3 -l -depends-on:feat/auth-1 -l +depends-on:feat/auth-1b
  saisonnier enqueue --hold -b feat/auth-1b --base feat/auth-1 -l feature:auth -l step:2 -l depends-on:feat/auth-1 "1b. Extract token validator"
  ```

## Multi-Repository Parcelle Registry & Inventory (`vignoble`)

- **List ceps and worker status across local and remote parcelles:** `vignoble [-w|--watch] [--watch-interval <secs>] [-s|--short] [--attention] [-u|--unread] [--status <status[,status...]>] [-f <label-filter>] [-n|--limit <N> | -a|--all]` (or `vignoble list [<parcelle>] [--by host|repo] [--host <host>] [--repo <repo>] [-w|--watch] [--watch-interval <secs>] [-s|--short] [--attention] [-u|--unread] [--status <status[,status...]>] [-f <label-filter>] [-n|--limit <N> | -a|--all] [--json]`; alias: `vignoble ls`; applies static `--host` and `--repo` filters from config before querying matching parcelles in parallel, filters active runs, queued tasks, and recent runs across parcelles by `--status`, `--attention` / `--needs-attention`, `-u` / `--unread`, and `-f` / `--filter` before applying `--limit` (default 20) or `--all`, renders a compact per-parcelle summary with `-s` / `--short`, refreshes in-place with `-w` / `--watch` (`--watch-interval <secs>`), shows `<parcelle>:<cep>`, branch sync status, lock reasons, `saisonnier`/`tmux` status, `{working}` / `{blocked}` / `{waiting}` agent markers, and `🔒 SSH auth required` hints, deduplicates version and drift once per host key, lists merged SSH `host` strings on `--by host` headers, and marks fallback repository keys with `(derived from directory name)`).
- **Plant a local or remote repository in `~/.config/vignoble/parcelles.toml`:** `vignoble plant [--name <name>] [--use-main | --no-use-main] [--sync-config] [-y|--yes] [<path|[user@]host:path>]` (resolves the canonical main repository root locally or over SSH even when invoked on a linked `cep` worktree, records the normalized `repo` key `<host>/<owner>/<name>` from `origin` when absent without overwriting an existing `repo` or storing a directory-name fallback, prompts once on first interactive plant to set `cep.use-main-worktree` when unset, disambiguates duplicate local basenames as `<parent>/<repo>` or derives `<short-host>/<repo>` for remote parcelles, checks remote `vignoble` / `tmux` availability with optional bootstrap, and pushes `~/.config/vignoble/repos/<repo>.toml` when `--sync-config` is passed; `[parcelle.<name>]` entries also accept optional hand-written `repo` and `host_alias` keys).
- **Backfill or refresh parcelle repository keys:** `vignoble plant --refresh <parcelle>|--all [--force]` (re-reads `origin` for one parcelle or all registered parcelles in parallel with a 5 s SSH timeout to fill missing `repo` keys in `parcelles.toml`, or overwrites existing keys when `--force` is passed; `vignoble postinstall` also runs this backfill non-fatally across all build flavors).
- **Uproot a registered parcelle from `~/.config/vignoble/parcelles.toml`:** `vignoble uproot [<parcelle>]` (alias: `vignoble rm [<parcelle>]`; defaults to `.`, and resolves by full name, short name, host key for the current repository, name prefix, local path, or remote `[user@]host:path`).
- **Visit or claim a cep across local and remote parcelles:** `vignoble visit <parcelle>[:<cep>] [--claim] [--create]` (`cd`s into the local worktree or opens an interactive `ssh -t` + `tmux` session in the remote `cep` directory when `eval "$(vignoble shell-init)"` is enabled; `<host>` / `<host>:<cep>` resolves to the parcelle on that host for the current repository).
- **Update `vignoble` on remote parcelles or hosts over SSH:** `vignoble update --host <host>` to update one remote machine by host key (short SSH host label or `host_alias`), `vignoble update -P <parcelle>` (or `--parcelle <parcelle>`) to update a single parcelle, or `vignoble update --all` to update each remote machine once in parallel, deduplicated by host key and connecting via the first registered SSH host string in each group (pass `--check` to check for updates without installing).
- **Manage parcelles in the web UI:** `vignoble ui` (starts inside or outside a Git repository, switches across local and remote parcelles, and plants an unplanted current repository into `~/.config/vignoble/parcelles.toml`).
"#,
        working = AGENT_WORKING_SYMBOL,
        blocked = AGENT_BLOCKED_SYMBOL,
        waiting = AGENT_WAITING_SYMBOL,
        unread = RUN_UNREAD_SYMBOL,
    )
}

fn render_plugin_template(template: &str, version: &str, install_dir: &Path) -> String {
    template
        .replace("{{version}}", version)
        .replace("{{working_symbol}}", AGENT_WORKING_SYMBOL)
        .replace("{{blocked_symbol}}", AGENT_BLOCKED_SYMBOL)
        .replace("{{waiting_symbol}}", AGENT_WAITING_SYMBOL)
        .replace("{{unread_symbol}}", RUN_UNREAD_SYMBOL)
        .replace("{{install_dir}}", &install_dir.to_string_lossy())
}

fn render_json_value(value: &Value, version: &str, install_dir: &Path) -> Value {
    match value {
        Value::String(s) => Value::String(render_plugin_template(s, version, install_dir)),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| render_json_value(item, version, install_dir))
                .collect(),
        ),
        Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                out.insert(
                    render_plugin_template(k, version, install_dir),
                    render_json_value(v, version, install_dir),
                );
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

pub fn execute(cmd: &PluginCommand, version: &str) -> Result<()> {
    let expand_ctx = PathExpandContext::from_env()?;
    let config = EffectiveConfig::load_global_only(&expand_ctx)?;
    execute_with_config(cmd, &config, &expand_ctx, version)
}

pub fn execute_with_config(
    cmd: &PluginCommand,
    config: &EffectiveConfig,
    expand_ctx: &PathExpandContext,
    version: &str,
) -> Result<()> {
    let profiles = &config.profiles;
    match cmd {
        PluginCommand::Install { agents, agent } => {
            let selected = resolve_agents_or_pick(
                agents,
                agent.as_deref(),
                profiles,
                expand_ctx,
                "Select agents to install (Space to toggle, Enter to confirm)",
                "vignoble plugin install claude pi",
            )?;
            for slug in &selected {
                install_agent(slug, profiles, expand_ctx, version)?;
                let display_name = profiles
                    .get(slug)
                    .map(|p| p.display_name(slug))
                    .unwrap_or(slug);
                let install_dir = agent_install_dir(slug, profiles, expand_ctx)
                    .unwrap_or_else(|| PathBuf::from("."));
                println!(
                    "{}Installed vignoble plugin for {} ({})",
                    color_str(GREEN_TICK_SYMBOL, "green"),
                    display_name,
                    install_dir.display()
                );
            }
            if config.default_profile.is_none() && !selected.is_empty() {
                configure_default_profile_after_install(&selected, profiles, expand_ctx)?;
            }
            Ok(())
        }
        _ => execute_with_profiles(cmd, profiles, expand_ctx, version),
    }
}

fn configure_default_profile_after_install(
    installed_slugs: &[String],
    profiles: &BTreeMap<String, ProfileConfig>,
    expand_ctx: &PathExpandContext,
) -> Result<()> {
    let config_path = global_config_file_path(expand_ctx);
    match installed_slugs {
        [only] => {
            persist_default_profile(&config_path, only)?;
            let display_name = profiles
                .get(only)
                .map(|p| p.display_name(only))
                .unwrap_or(only);
            println!(
                "{}Set default agent profile to '{}' ({}) in {}",
                color_str(GREEN_TICK_SYMBOL, "green"),
                only,
                display_name,
                config_path.display()
            );
        }
        many if !many.is_empty() => {
            if std::io::stdin().is_terminal() && std::io::stderr().is_terminal() {
                let default_idx = preselect_default_profile_index(profiles, many, expand_ctx);
                let items: Vec<String> = many
                    .iter()
                    .map(|slug| {
                        let display = profiles
                            .get(slug)
                            .map(|p| p.display_name(slug))
                            .unwrap_or(slug);
                        if display == slug {
                            slug.clone()
                        } else {
                            format!("{} ({})", display, slug)
                        }
                    })
                    .collect();
                if let Some(idx) = Select::with_theme(&ColorfulTheme::default())
                    .with_prompt("Select default coding agent for saisonnier")
                    .items(&items)
                    .default(default_idx)
                    .interact_on_opt(&Term::stderr())
                    .context("Failed to display default agent picker")?
                {
                    let chosen = &many[idx];
                    persist_default_profile(&config_path, chosen)?;
                    let display_name = profiles
                        .get(chosen)
                        .map(|p| p.display_name(chosen))
                        .unwrap_or(chosen);
                    println!(
                        "{}Set default agent profile to '{}' ({}) in {}",
                        color_str(GREEN_TICK_SYMBOL, "green"),
                        chosen,
                        display_name,
                        config_path.display()
                    );
                }
            } else {
                println!(
                    "Tip: Set `default_profile = \"{}\"` under `[saisonnier]` in {} to choose a default agent.",
                    many[0],
                    config_path.display()
                );
            }
        }
        _ => {}
    }
    Ok(())
}

pub fn execute_with_profiles(
    cmd: &PluginCommand,
    profiles: &BTreeMap<String, ProfileConfig>,
    expand_ctx: &PathExpandContext,
    version: &str,
) -> Result<()> {
    match cmd {
        PluginCommand::Install { agents, agent } => {
            let selected = resolve_agents_or_pick(
                agents,
                agent.as_deref(),
                profiles,
                expand_ctx,
                "Select agents to install (Space to toggle, Enter to confirm)",
                "vignoble plugin install claude pi",
            )?;
            for slug in selected {
                install_agent(&slug, profiles, expand_ctx, version)?;
                let display_name = profiles
                    .get(&slug)
                    .map(|p| p.display_name(&slug))
                    .unwrap_or(&slug);
                let install_dir = agent_install_dir(&slug, profiles, expand_ctx)
                    .unwrap_or_else(|| PathBuf::from("."));
                println!(
                    "{}Installed vignoble plugin for {} ({})",
                    color_str(GREEN_TICK_SYMBOL, "green"),
                    display_name,
                    install_dir.display()
                );
            }
            Ok(())
        }
        PluginCommand::Upgrade => {
            let upgraded = upgrade_installed_with_profiles(profiles, expand_ctx, version)?;
            if upgraded.is_empty() {
                println!("No installed agent plugins found to upgrade.");
            } else {
                for name in upgraded {
                    println!(
                        "{}Upgraded vignoble plugin for {} to v{}",
                        color_str(GREEN_TICK_SYMBOL, "green"),
                        name,
                        version
                    );
                }
            }
            Ok(())
        }
        PluginCommand::Uninstall { agents, agent } => {
            let selected = resolve_agents_or_pick(
                agents,
                agent.as_deref(),
                profiles,
                expand_ctx,
                "Select agents to uninstall (Space to toggle, Enter to confirm)",
                "vignoble plugin uninstall claude pi",
            )?;
            for slug in selected {
                uninstall_agent(&slug, profiles, expand_ctx)?;
                let display_name = profiles
                    .get(&slug)
                    .map(|p| p.display_name(&slug))
                    .unwrap_or(&slug);
                println!(
                    "{}Removed vignoble plugin from {}",
                    color_str(GREEN_TICK_SYMBOL, "green"),
                    display_name
                );
            }
            Ok(())
        }
        PluginCommand::Status => {
            print_status(profiles, expand_ctx, version);
            Ok(())
        }
    }
}

pub fn upgrade_installed_with_profiles(
    profiles: &BTreeMap<String, ProfileConfig>,
    expand_ctx: &PathExpandContext,
    version: &str,
) -> Result<Vec<String>> {
    let mut upgraded = Vec::new();
    for (slug, profile, _) in plugin_capable_profiles(profiles) {
        if is_agent_installed(slug, profiles, expand_ctx) {
            install_agent(slug, profiles, expand_ctx, version)?;
            upgraded.push(profile.display_name(slug).to_string());
        }
    }
    Ok(upgraded)
}

pub fn agent_skill_path(
    slug: &str,
    profiles: &BTreeMap<String, ProfileConfig>,
    expand_ctx: &PathExpandContext,
) -> Option<PathBuf> {
    let plugin = profiles.get(slug)?.plugin.as_ref()?;
    if !plugin.is_configured() {
        return None;
    }
    Some(expand_ctx.expand_path(&plugin.skill_path))
}

pub fn agent_install_dir(
    slug: &str,
    profiles: &BTreeMap<String, ProfileConfig>,
    expand_ctx: &PathExpandContext,
) -> Option<PathBuf> {
    let plugin = profiles.get(slug)?.plugin.as_ref()?;
    if !plugin.is_configured() {
        return None;
    }
    Some(expand_ctx.expand_path(&plugin.install_dir))
}

pub fn is_agent_installed(
    slug: &str,
    profiles: &BTreeMap<String, ProfileConfig>,
    expand_ctx: &PathExpandContext,
) -> bool {
    agent_skill_path(slug, profiles, expand_ctx)
        .map(|p| p.is_file())
        .unwrap_or(false)
}

pub fn installed_skill_version(skill_path: &Path) -> Option<String> {
    let content = fs::read_to_string(skill_path).ok()?;
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("version:") {
            return Some(rest.trim().to_string());
        }
    }
    None
}

pub fn install_agent(
    slug: &str,
    profiles: &BTreeMap<String, ProfileConfig>,
    expand_ctx: &PathExpandContext,
    version: &str,
) -> Result<()> {
    let profile = profiles
        .get(slug)
        .with_context(|| format!("Unknown agent profile '{}'", slug))?;
    let plugin = profile
        .plugin
        .as_ref()
        .filter(|p| p.is_configured())
        .with_context(|| format!("Agent profile '{}' has no plugin configuration", slug))?;

    let install_dir = expand_ctx.expand_path(&plugin.install_dir);
    let skill_path = expand_ctx.expand_path(&plugin.skill_path);
    atomic_write_file(&skill_path, render_skill_md(version).as_bytes())
        .with_context(|| format!("Failed to write {}", skill_path.display()))?;

    for file_spec in &plugin.files {
        let target_path = expand_ctx.expand_path(&file_spec.path);
        let rendered = render_plugin_template(&file_spec.content, version, &install_dir);
        atomic_write_file(&target_path, rendered.as_bytes())
            .with_context(|| format!("Failed to write {}", target_path.display()))?;
    }

    apply_json_patches(&plugin.json_patches, expand_ctx, version, &install_dir)?;
    apply_toml_patches(&plugin.toml_patches, expand_ctx, version, &install_dir)?;

    Ok(())
}

pub fn uninstall_agent(
    slug: &str,
    profiles: &BTreeMap<String, ProfileConfig>,
    expand_ctx: &PathExpandContext,
) -> Result<()> {
    let profile = profiles
        .get(slug)
        .with_context(|| format!("Unknown agent profile '{}'", slug))?;
    let plugin = profile
        .plugin
        .as_ref()
        .filter(|p| p.is_configured())
        .with_context(|| format!("Agent profile '{}' has no plugin configuration", slug))?;

    let skill_path = expand_ctx.expand_path(&plugin.skill_path);
    if skill_path.is_file() {
        fs::remove_file(&skill_path)
            .with_context(|| format!("Failed to remove {}", skill_path.display()))?;
    }

    for file_spec in &plugin.files {
        let target_path = expand_ctx.expand_path(&file_spec.path);
        if target_path.is_file() {
            fs::remove_file(&target_path)
                .with_context(|| format!("Failed to remove {}", target_path.display()))?;
        }
    }

    for dir_spec in &plugin.cleanup_dirs {
        let dir_path = expand_ctx.expand_path(dir_spec);
        if dir_path.exists() {
            fs::remove_dir_all(&dir_path)
                .with_context(|| format!("Failed to remove directory {}", dir_path.display()))?;
        }
    }

    revert_json_patches(&plugin.json_patches, expand_ctx)?;
    revert_toml_patches(&plugin.toml_patches, expand_ctx)?;

    Ok(())
}

fn read_json_object_or_default(path: &Path) -> Result<Value> {
    if !path.is_file() {
        return Ok(json!({}));
    }
    let raw = fs::read_to_string(path)
        .with_context(|| format!("Failed to read JSON file {}", path.display()))?;
    if raw.trim().is_empty() {
        return Ok(json!({}));
    }
    let parsed: Value = serde_json::from_str(&raw)
        .with_context(|| format!("Failed to parse JSON in {}", path.display()))?;
    Ok(parsed)
}

fn ensure_parent_object<'a>(
    root: &'a mut Value,
    pointer: &[String],
    file_path: &Path,
) -> Result<(&'a mut serde_json::Map<String, Value>, String)> {
    let Some((leaf, parents)) = pointer.split_last() else {
        bail!(
            "JSON patch pointer in {} must not be empty",
            file_path.display()
        );
    };

    let mut current = root;
    for segment in parents {
        let obj = current.as_object_mut().with_context(|| {
            format!(
                "Expected JSON object while traversing '{}' in {}",
                segment,
                file_path.display()
            )
        })?;
        current = obj.entry(segment.clone()).or_insert_with(|| json!({}));
    }

    let parent_obj = current
        .as_object_mut()
        .with_context(|| format!("Expected JSON object in {}", file_path.display()))?;
    Ok((parent_obj, leaf.clone()))
}

fn apply_json_patches(
    patches: &[JsonPatchSpec],
    expand_ctx: &PathExpandContext,
    version: &str,
    install_dir: &Path,
) -> Result<()> {
    let mut touched_paths: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    for patch in patches {
        let path = expand_ctx.expand_path(&patch.path);
        if seen.insert(path.clone()) {
            touched_paths.push(path);
        }
    }

    for target_path in touched_paths {
        let mut doc = read_json_object_or_default(&target_path)?;
        for patch in patches {
            if expand_ctx.expand_path(&patch.path) != target_path {
                continue;
            }
            match &patch.op {
                JsonPatchOp::SetKey { pointer, value } => {
                    let rendered_val = render_json_value(value, version, install_dir);
                    let (parent_obj, leaf_key) =
                        ensure_parent_object(&mut doc, pointer, &target_path)?;
                    parent_obj.insert(leaf_key, rendered_val);
                }
                JsonPatchOp::UpsertArrayBySubstring {
                    pointer,
                    match_substring,
                    value,
                } => {
                    let rendered_val = render_json_value(value, version, install_dir);
                    let rendered_match =
                        render_plugin_template(match_substring, version, install_dir);
                    let (parent_obj, leaf_key) =
                        ensure_parent_object(&mut doc, pointer, &target_path)?;
                    let arr_val = parent_obj
                        .entry(leaf_key.clone())
                        .or_insert_with(|| json!([]));
                    let arr = arr_val.as_array_mut().with_context(|| {
                        format!(
                            "Expected JSON array at '{}' in {}",
                            leaf_key,
                            target_path.display()
                        )
                    })?;
                    if let Some(existing_slot) = arr.iter_mut().find(|item| {
                        serde_json::to_string(item)
                            .map(|s| s.contains(&rendered_match))
                            .unwrap_or(false)
                    }) {
                        *existing_slot = rendered_val;
                    } else {
                        arr.push(rendered_val);
                    }
                }
            }
        }
        let serialized = serde_json::to_string_pretty(&doc)?;
        atomic_write_file(&target_path, serialized.as_bytes())
            .with_context(|| format!("Failed to write {}", target_path.display()))?;
    }

    Ok(())
}

fn revert_json_patches(patches: &[JsonPatchSpec], expand_ctx: &PathExpandContext) -> Result<()> {
    let mut touched_paths: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    for patch in patches {
        let path = expand_ctx.expand_path(&patch.path);
        if path.is_file() && seen.insert(path.clone()) {
            touched_paths.push(path);
        }
    }

    for target_path in touched_paths {
        let mut doc = read_json_object_or_default(&target_path)?;
        for patch in patches {
            if expand_ctx.expand_path(&patch.path) != target_path {
                continue;
            }
            match &patch.op {
                JsonPatchOp::SetKey { pointer, .. } => {
                    let Some((leaf, parents)) = pointer.split_last() else {
                        continue;
                    };
                    let mut current = Some(&mut doc);
                    for segment in parents {
                        current = current
                            .and_then(Value::as_object_mut)
                            .and_then(|obj| obj.get_mut(segment));
                    }
                    if let Some(parent_obj) = current.and_then(Value::as_object_mut) {
                        parent_obj.remove(leaf);
                    }
                }
                JsonPatchOp::UpsertArrayBySubstring {
                    pointer,
                    match_substring,
                    ..
                } => {
                    let Some((leaf, parents)) = pointer.split_last() else {
                        continue;
                    };
                    let mut current = Some(&mut doc);
                    for segment in parents {
                        current = current
                            .and_then(Value::as_object_mut)
                            .and_then(|obj| obj.get_mut(segment));
                    }
                    if let Some(arr) = current
                        .and_then(Value::as_object_mut)
                        .and_then(|obj| obj.get_mut(leaf))
                        .and_then(Value::as_array_mut)
                    {
                        arr.retain(|item| {
                            !serde_json::to_string(item)
                                .map(|s| s.contains(match_substring))
                                .unwrap_or(false)
                        });
                    }
                }
            }
        }
        let serialized = serde_json::to_string_pretty(&doc)?;
        atomic_write_file(&target_path, serialized.as_bytes())
            .with_context(|| format!("Failed to write {}", target_path.display()))?;
    }

    Ok(())
}

fn read_toml_doc_or_default(path: &Path) -> Result<DocumentMut> {
    if !path.is_file() {
        return Ok(DocumentMut::new());
    }
    let raw = fs::read_to_string(path)
        .with_context(|| format!("Failed to read TOML file {}", path.display()))?;
    if raw.trim().is_empty() {
        return Ok(DocumentMut::new());
    }
    raw.parse::<DocumentMut>()
        .with_context(|| format!("Failed to parse TOML in {}", path.display()))
}

fn apply_toml_patches(
    patches: &[TomlPatchSpec],
    expand_ctx: &PathExpandContext,
    version: &str,
    install_dir: &Path,
) -> Result<()> {
    let mut touched_paths: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    for patch in patches {
        let path = expand_ctx.expand_path(&patch.path);
        if seen.insert(path.clone()) {
            touched_paths.push(path);
        }
    }

    for target_path in touched_paths {
        let mut doc = read_toml_doc_or_default(&target_path)?;
        for patch in patches {
            if expand_ctx.expand_path(&patch.path) != target_path {
                continue;
            }
            match &patch.op {
                TomlPatchOp::UpsertArrayOfTablesBySubstring {
                    key,
                    match_substring,
                    entries,
                } => {
                    let rendered_match =
                        render_plugin_template(match_substring, version, install_dir);
                    if !matches!(doc.get(key), Some(Item::ArrayOfTables(_))) {
                        doc.insert(key, Item::ArrayOfTables(ArrayOfTables::new()));
                    }
                    let arr = doc
                        .get_mut(key)
                        .and_then(Item::as_array_of_tables_mut)
                        .with_context(|| {
                            format!(
                                "Expected TOML array of tables at '[[{}]]' in {}",
                                key,
                                target_path.display()
                            )
                        })?;

                    let mut retained = ArrayOfTables::new();
                    for existing in arr.iter() {
                        if !existing.to_string().contains(&rendered_match) {
                            retained.push(existing.clone());
                        }
                    }
                    for entry in entries {
                        let mut table = Table::new();
                        for (field_k, field_v) in entry {
                            let rendered_v = render_plugin_template(field_v, version, install_dir);
                            table.insert(field_k, Item::Value(TomlValue::from(rendered_v)));
                        }
                        retained.push(table);
                    }
                    *arr = retained;
                }
            }
        }
        let serialized = doc.to_string();
        atomic_write_file(&target_path, serialized.as_bytes())
            .with_context(|| format!("Failed to write {}", target_path.display()))?;
    }

    Ok(())
}

fn revert_toml_patches(patches: &[TomlPatchSpec], expand_ctx: &PathExpandContext) -> Result<()> {
    let mut touched_paths: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    for patch in patches {
        let path = expand_ctx.expand_path(&patch.path);
        if path.is_file() && seen.insert(path.clone()) {
            touched_paths.push(path);
        }
    }

    for target_path in touched_paths {
        let mut doc = read_toml_doc_or_default(&target_path)?;
        for patch in patches {
            if expand_ctx.expand_path(&patch.path) != target_path {
                continue;
            }
            match &patch.op {
                TomlPatchOp::UpsertArrayOfTablesBySubstring {
                    key,
                    match_substring,
                    ..
                } => {
                    if let Some(arr) = doc.get_mut(key).and_then(Item::as_array_of_tables_mut) {
                        let mut retained = ArrayOfTables::new();
                        for existing in arr.iter() {
                            if !existing.to_string().contains(match_substring) {
                                retained.push(existing.clone());
                            }
                        }
                        if retained.is_empty() {
                            doc.remove(key);
                        } else {
                            *arr = retained;
                        }
                    }
                }
            }
        }
        let serialized = doc.to_string();
        atomic_write_file(&target_path, serialized.as_bytes())
            .with_context(|| format!("Failed to write {}", target_path.display()))?;
    }

    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentPluginState {
    NotInstalled,
    Installed {
        version: String,
    },
    Outdated {
        installed_version: String,
        current_version: String,
    },
}

pub fn agent_plugin_state(
    slug: &str,
    profiles: &BTreeMap<String, ProfileConfig>,
    expand_ctx: &PathExpandContext,
    current_version: &str,
) -> Option<AgentPluginState> {
    let skill_path = agent_skill_path(slug, profiles, expand_ctx)?;
    match installed_skill_version(&skill_path) {
        Some(v) if v == current_version => Some(AgentPluginState::Installed { version: v }),
        Some(v) => Some(AgentPluginState::Outdated {
            installed_version: v,
            current_version: current_version.to_string(),
        }),
        None => Some(AgentPluginState::NotInstalled),
    }
}

pub fn print_status(
    profiles: &BTreeMap<String, ProfileConfig>,
    expand_ctx: &PathExpandContext,
    current_version: &str,
) {
    for (slug, profile, plugin) in plugin_capable_profiles(profiles) {
        let display_name = profile.display_name(slug);
        let install_dir = expand_ctx.expand_path(&plugin.install_dir);
        match agent_plugin_state(slug, profiles, expand_ctx, current_version) {
            Some(AgentPluginState::Installed { version }) => {
                println!(
                    "{}{}: {} ({})",
                    color_str(GREEN_TICK_SYMBOL, "green"),
                    display_name,
                    color_str(&format!("installed (v{})", version), "green"),
                    install_dir.display()
                );
            }
            Some(AgentPluginState::Outdated {
                installed_version,
                current_version,
            }) => {
                println!(
                    "{}{}: {} ({})",
                    color_str(GREEN_TICK_SYMBOL, "green"),
                    display_name,
                    color_str(
                        &format!(
                            "outdated (v{}, current: v{})",
                            installed_version, current_version
                        ),
                        "orange"
                    ),
                    install_dir.display()
                );
            }
            _ => {
                println!(
                    "{}{}: {}",
                    color_str(RED_CROSS_SYMBOL, "red"),
                    display_name,
                    color_str("not installed", "grey")
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_plugin_install_upgrade_and_uninstall_across_all_builtin_agents() {
        let tmp = tempdir().unwrap();
        let expand_ctx = PathExpandContext::for_home(tmp.path());
        let profiles = EffectiveConfig::default().profiles;

        // Pre-populate ~/.claude/settings.json and ~/.codex/hooks.json with existing user config
        let claude_settings_path = tmp.path().join(".claude").join("settings.json");
        fs::create_dir_all(claude_settings_path.parent().unwrap()).unwrap();
        fs::write(
            &claude_settings_path,
            r#"{"theme": "dark", "enabledPlugins": {"other@plugin": true}}"#,
        )
        .unwrap();

        let codex_hooks_path = tmp.path().join(".codex").join("hooks.json");
        fs::create_dir_all(codex_hooks_path.parent().unwrap()).unwrap();
        fs::write(
            &codex_hooks_path,
            r#"{"hooks": {"UserPromptSubmit": [{"hooks": [{"type": "command", "command": "echo user-hook"}]}]}}"#,
        )
        .unwrap();

        let vibe_hooks_path = tmp.path().join(".vibe").join("hooks.toml");
        fs::create_dir_all(vibe_hooks_path.parent().unwrap()).unwrap();
        fs::write(
            &vibe_hooks_path,
            "user_setting = \"keep-me\"\n\n[[hooks]]\nevent = \"pre_agent\"\ncommand = \"echo custom-vibe-hook\"\n",
        )
        .unwrap();

        execute_with_profiles(
            &PluginCommand::Install {
                agents: vec!["all".to_string()],
                agent: None,
            },
            &profiles,
            &expand_ctx,
            "0.1.0",
        )
        .unwrap();

        for slug in ["claude", "codex", "opencode", "pi", "vibe"] {
            assert!(
                is_agent_installed(slug, &profiles, &expand_ctx),
                "{} should be installed",
                slug
            );
            let skill_path = agent_skill_path(slug, &profiles, &expand_ctx).unwrap();
            assert!(skill_path.is_file(), "{} SKILL.md missing", slug);
            assert_eq!(
                installed_skill_version(&skill_path).as_deref(),
                Some("0.1.0")
            );
            let skill_md = fs::read_to_string(&skill_path).unwrap();
            assert!(skill_md.contains(
                r#"description: "Load before running any git worktree command or whenever you need a separate or isolated checkout of a branch or PR. Do not run git worktree add, remove, or prune directly. Use cep instead. Also use to inspect branch stages or clean merged branches (sarment), run or queue autonomous agent tasks (saisonnier), or manage local and remote parcelles (vignoble).""#
            ));
            assert!(skill_md.contains(
                "cep claim -b <branch> [--base <ref>] -m \"<reason>\" --create --print-path"
            ));
            assert!(skill_md.contains(
                "cep claim [target] [-P <parcelle>] -b <branch> [--base <ref>] -m \"<reason>\" [--create] [--print-path]"
            ));
            assert!(skill_md.contains("raw `git worktree add/remove/prune`"));
            assert!(skill_md.contains("saisonnier run"));
            assert!(skill_md.contains("/detach"));
            assert!(skill_md.contains("saisonnier detach"));
            assert!(skill_md.contains("--sync-config"));
            assert!(skill_md.contains("vignoble plant"));
            assert!(skill_md.contains("vignoble plant --refresh"));
            assert!(skill_md.contains("--by host|repo"));
            assert!(skill_md.contains("vignoble visit"));
            assert!(skill_md.contains("vignoble update --host"));
            assert!(skill_md.contains("vignoble update -P"));
            assert!(skill_md.contains("vignoble update --all"));
            assert!(skill_md.contains("SAISONNIER_BASE"));
            assert!(skill_md.contains("PI_CLIPBOARD_OSC52=1"));
            assert!(skill_md.contains("Stacked Task Chains & In-Flight Splicing"));
            assert!(skill_md.contains("--base feat/auth-1"));
            assert!(skill_md.contains("-l feature:auth -l step:2"));
            assert!(skill_md.contains("saisonnier unhold --filter"));
            assert!(skill_md.contains("hooks.on_completed"));
            assert!(skill_md.contains("saisonnier edit -f feature:auth"));
            assert!(skill_md.contains("--turn <N|turn-id>"));
            assert!(skill_md.contains("Turns (N)"));
            for flag in [
                "--watch",
                "--watch-interval",
                "--short",
                "--attention",
                "--unread",
                "--status",
                "needs_fix",
            ] {
                assert!(skill_md.contains(flag), "skill_md missing {flag}");
            }
            assert!(!skill_md.contains("parcelle plant"));
            assert!(!skill_md.contains("parcelle visit"));
        }

        // Verify Pi extension content
        let pi_ext_path = tmp.path().join(".pi/agent/extensions/vignoble.ts");
        let pi_ext = fs::read_to_string(&pi_ext_path).unwrap();
        assert!(pi_ext.contains(r#"process.env.VIGNOBLE_SAISONNIER === "1""#));
        assert!(pi_ext.contains(r#"["agent-state", "check-pause"]"#));
        assert!(pi_ext.contains("if (res?.code === 0)"));
        assert!(pi_ext.contains("tool_result"));
        assert!(pi_ext.contains("turn_end"));
        assert!(pi_ext.contains(r#"pi.registerCommand("detach""#));
        assert!(pi_ext.contains("VIGNOBLE_TMUX_SOCKET"));

        // Verify Claude settings, hooks, & detach command
        assert!(tmp
            .path()
            .join(".local/share/vignoble/claude-plugin/commands/detach.md")
            .is_file());
        let claude_hooks_path = tmp
            .path()
            .join(".local/share/vignoble/claude-plugin/hooks/hooks.json");
        let claude_hooks: Value =
            serde_json::from_str(&fs::read_to_string(&claude_hooks_path).unwrap()).unwrap();
        let claude_post_tool = claude_hooks["hooks"]["PostToolUse"].as_array().unwrap();
        assert_eq!(claude_post_tool.len(), 1);
        assert!(serde_json::to_string(&claude_post_tool[0])
            .unwrap()
            .contains("vignoble agent-state post-tool || true"));
        let settings: Value =
            serde_json::from_str(&fs::read_to_string(&claude_settings_path).unwrap()).unwrap();
        assert_eq!(settings["theme"], "dark");
        assert_eq!(settings["enabledPlugins"]["other@plugin"], true);
        assert_eq!(settings["enabledPlugins"]["vignoble@vignoble-local"], true);

        // Verify Codex hooks preserve user hook and add vignoble hooks (including PostToolUse)
        let codex_hooks: Value =
            serde_json::from_str(&fs::read_to_string(&codex_hooks_path).unwrap()).unwrap();
        let prompt_hooks = codex_hooks["hooks"]["UserPromptSubmit"].as_array().unwrap();
        assert_eq!(prompt_hooks.len(), 2);
        let codex_post_tool = codex_hooks["hooks"]["PostToolUse"].as_array().unwrap();
        assert_eq!(codex_post_tool.len(), 1);
        assert!(serde_json::to_string(&codex_post_tool[0])
            .unwrap()
            .contains("vignoble agent-state post-tool || true"));

        // Verify OpenCode plugin
        let opencode_plugin = tmp.path().join(".config/opencode/plugins/vignoble.mjs");
        assert!(opencode_plugin.is_file());
        let opencode_src = fs::read_to_string(&opencode_plugin).unwrap();
        assert!(opencode_src.contains("function checkPause(cwd)"));
        assert!(opencode_src.contains(r#"["agent-state", "check-pause"]"#));
        assert!(opencode_src.contains("tool.execute.after"));
        assert!(opencode_src.contains("session.idle"));

        // Verify Mistral Vibe hooks.toml preserves user settings/hooks and adds vignoble hooks
        let vibe_hooks = fs::read_to_string(&vibe_hooks_path).unwrap();
        assert!(vibe_hooks.contains(r#"user_setting = "keep-me""#));
        assert!(vibe_hooks.contains(r#"command = "echo custom-vibe-hook""#));
        assert!(vibe_hooks.contains(r#"event = "pre_agent""#));
        assert!(vibe_hooks.contains(r#"event = "notification""#));
        assert!(vibe_hooks.contains(r#"event = "post_agent""#));
        assert!(vibe_hooks.contains(r#"event = "session_end""#));
        assert!(vibe_hooks.contains(AGENT_WORKING_SYMBOL));
        assert!(vibe_hooks.contains(AGENT_BLOCKED_SYMBOL));
        assert!(vibe_hooks.contains(AGENT_WAITING_SYMBOL));

        // Upgrade installed plugins to 0.2.0 and verify idempotency
        let upgraded = upgrade_installed_with_profiles(&profiles, &expand_ctx, "0.2.0").unwrap();
        assert_eq!(
            upgraded,
            vec!["Claude Code", "Codex", "OpenCode", "Pi", "Mistral Vibe"]
        );
        let codex_hooks_after_upgrade: Value =
            serde_json::from_str(&fs::read_to_string(&codex_hooks_path).unwrap()).unwrap();
        assert_eq!(
            codex_hooks_after_upgrade["hooks"]["UserPromptSubmit"]
                .as_array()
                .unwrap()
                .len(),
            2
        );

        // Uninstall all
        execute_with_profiles(
            &PluginCommand::Uninstall {
                agents: vec!["all".to_string()],
                agent: None,
            },
            &profiles,
            &expand_ctx,
            "0.2.0",
        )
        .unwrap();

        for slug in ["claude", "codex", "opencode", "pi", "vibe"] {
            assert!(
                !is_agent_installed(slug, &profiles, &expand_ctx),
                "{} should be uninstalled",
                slug
            );
        }
        assert!(!pi_ext_path.exists());
        assert!(!opencode_plugin.exists());
        assert!(vibe_hooks_path.is_file());
        let vibe_hooks_after_uninstall = fs::read_to_string(&vibe_hooks_path).unwrap();
        assert!(vibe_hooks_after_uninstall.contains(r#"user_setting = "keep-me""#));
        assert!(vibe_hooks_after_uninstall.contains(r#"command = "echo custom-vibe-hook""#));
        assert!(!vibe_hooks_after_uninstall.contains("vignoble agent-state"));

        let settings_after: Value =
            serde_json::from_str(&fs::read_to_string(&claude_settings_path).unwrap()).unwrap();
        assert_eq!(settings_after["theme"], "dark");
        assert_eq!(settings_after["enabledPlugins"]["other@plugin"], true);
        assert!(settings_after["enabledPlugins"]
            .get("vignoble@vignoble-local")
            .is_none());

        let codex_hooks_after_uninstall: Value =
            serde_json::from_str(&fs::read_to_string(&codex_hooks_path).unwrap()).unwrap();
        let remaining_prompt_hooks = codex_hooks_after_uninstall["hooks"]["UserPromptSubmit"]
            .as_array()
            .unwrap();
        assert_eq!(remaining_prompt_hooks.len(), 1);
        assert!(serde_json::to_string(&remaining_prompt_hooks[0])
            .unwrap()
            .contains("user-hook"));
    }

    #[test]
    fn test_parse_agent_args_validates_and_deduplicates() {
        let profiles = EffectiveConfig::default().profiles;
        assert_eq!(
            parse_agent_args(&["pi".to_string()], None, &profiles).unwrap(),
            vec!["pi".to_string()]
        );
        assert_eq!(
            parse_agent_args(
                &["claude".to_string(), "PI".to_string(), "vibe".to_string()],
                Some("codex"),
                &profiles
            )
            .unwrap(),
            vec![
                "codex".to_string(),
                "claude".to_string(),
                "pi".to_string(),
                "vibe".to_string()
            ]
        );
        assert_eq!(
            parse_agent_args(&["all".to_string()], None, &profiles).unwrap(),
            vec![
                "claude".to_string(),
                "codex".to_string(),
                "opencode".to_string(),
                "pi".to_string(),
                "vibe".to_string()
            ]
        );
        assert!(parse_agent_args(&["unknown".to_string()], None, &profiles).is_err());
    }

    #[test]
    fn test_builtin_agents_plugin_lifecycle_and_state_transition_parity() {
        use saisonnier::config::BUILTIN_PROFILE_SLUGS;

        let profiles = EffectiveConfig::default().profiles;
        let capable = plugin_capable_profiles(&profiles);
        let capable_slugs: Vec<&str> = capable.iter().map(|(slug, _, _)| *slug).collect();
        assert_eq!(capable_slugs, BUILTIN_PROFILE_SLUGS);

        for (slug, _profile, plugin) in capable {
            let tmp = tempdir().unwrap();
            let expand_ctx = PathExpandContext::for_home(tmp.path());

            // Pre-populate any JSON files targeted by `json_patches` with user config and hooks
            // to verify non-destructive install, idempotent upgrade, and clean uninstall.
            for patch in &plugin.json_patches {
                let target_path = expand_ctx.expand_path(&patch.path);
                let mut doc = read_json_object_or_default(&target_path).unwrap();
                doc.as_object_mut()
                    .unwrap()
                    .insert("userSetting".to_string(), json!("preserve-me"));
                match &patch.op {
                    JsonPatchOp::SetKey { pointer, .. } => {
                        let (parent, _) =
                            ensure_parent_object(&mut doc, pointer, &target_path).unwrap();
                        parent.insert("userEntry".to_string(), json!(true));
                    }
                    JsonPatchOp::UpsertArrayBySubstring { pointer, .. } => {
                        let (parent, leaf) =
                            ensure_parent_object(&mut doc, pointer, &target_path).unwrap();
                        parent.insert(
                            leaf,
                            json!([{
                                "hooks": [{
                                    "type": "command",
                                    "command": "echo custom-user-hook"
                                }]
                            }]),
                        );
                    }
                }
                atomic_write_file(
                    &target_path,
                    serde_json::to_string_pretty(&doc).unwrap().as_bytes(),
                )
                .unwrap();
            }
            for patch in &plugin.toml_patches {
                let target_path = expand_ctx.expand_path(&patch.path);
                match &patch.op {
                    TomlPatchOp::UpsertArrayOfTablesBySubstring { key, .. } => {
                        let initial = format!(
                            "user_setting = \"preserve-me\"\n\n[[{}]]\nevent = \"pre_agent\"\ncommand = \"echo custom-user-hook\"\n",
                            key
                        );
                        atomic_write_file(&target_path, initial.as_bytes()).unwrap();
                    }
                }
            }

            // 1. Initial status is NotInstalled
            assert_eq!(
                agent_plugin_state(slug, &profiles, &expand_ctx, "0.1.0"),
                Some(AgentPluginState::NotInstalled),
                "{} should start not installed",
                slug
            );

            // 2. Install v0.1.0 -> verify status, SKILL.md, and all 4 lifecycle state transitions
            execute_with_profiles(
                &PluginCommand::Install {
                    agents: vec![slug.to_string()],
                    agent: None,
                },
                &profiles,
                &expand_ctx,
                "0.1.0",
            )
            .unwrap();

            assert_eq!(
                agent_plugin_state(slug, &profiles, &expand_ctx, "0.1.0"),
                Some(AgentPluginState::Installed {
                    version: "0.1.0".to_string()
                }),
                "{} should report installed (v0.1.0)",
                slug
            );
            assert_eq!(
                agent_plugin_state(slug, &profiles, &expand_ctx, "0.2.0"),
                Some(AgentPluginState::Outdated {
                    installed_version: "0.1.0".to_string(),
                    current_version: "0.2.0".to_string(),
                }),
                "{} should report outdated against v0.2.0",
                slug
            );

            let skill_path = agent_skill_path(slug, &profiles, &expand_ctx).unwrap();
            let skill_md = fs::read_to_string(&skill_path).unwrap();
            assert!(
                skill_md.contains("version: 0.1.0"),
                "{} SKILL.md version",
                slug
            );
            assert!(skill_md.contains(AGENT_WORKING_SYMBOL));
            assert!(skill_md.contains(AGENT_BLOCKED_SYMBOL));
            assert!(skill_md.contains(AGENT_WAITING_SYMBOL));
            assert!(skill_md.contains(RUN_UNREAD_SYMBOL));

            let mut combined_hook_artifacts = String::new();
            for file_spec in &plugin.files {
                let path = expand_ctx.expand_path(&file_spec.path);
                assert!(
                    path.is_file(),
                    "{} missing plugin file {}",
                    slug,
                    path.display()
                );
                let content = fs::read_to_string(&path).unwrap();
                combined_hook_artifacts.push_str(&content);
                combined_hook_artifacts.push('\n');
            }
            for patch in &plugin.json_patches {
                let path = expand_ctx.expand_path(&patch.path);
                assert!(
                    path.is_file(),
                    "{} missing json_patch target {}",
                    slug,
                    path.display()
                );
                let content = fs::read_to_string(&path).unwrap();
                combined_hook_artifacts.push_str(&content);
                combined_hook_artifacts.push('\n');
            }
            for patch in &plugin.toml_patches {
                let path = expand_ctx.expand_path(&patch.path);
                assert!(
                    path.is_file(),
                    "{} missing toml_patch target {}",
                    slug,
                    path.display()
                );
                let content = fs::read_to_string(&path).unwrap();
                combined_hook_artifacts.push_str(&content);
                combined_hook_artifacts.push('\n');
            }

            // Every built-in agent's rendered plugin artifacts must wire working (🤖),
            // blocked (❓), waiting (💬), and clear transitions via `vignoble agent-state`.
            for required_token in [
                "agent-state",
                AGENT_WORKING_SYMBOL,
                AGENT_BLOCKED_SYMBOL,
                AGENT_WAITING_SYMBOL,
                "clear",
            ] {
                assert!(
                    combined_hook_artifacts.contains(required_token),
                    "Built-in agent '{}' plugin artifacts missing lifecycle token '{}'",
                    slug,
                    required_token
                );
            }
            match slug {
                "claude" | "codex" => {
                    assert!(
                        combined_hook_artifacts.contains("PostToolUse")
                            && combined_hook_artifacts.contains("post-tool"),
                        "Built-in agent '{}' plugin artifacts missing PostToolUse pause hook",
                        slug
                    );
                }
                "pi" | "opencode" => {
                    assert!(
                        combined_hook_artifacts.contains("check-pause"),
                        "Built-in agent '{}' plugin artifacts missing check-pause hook",
                        slug
                    );
                }
                _ => {}
            }
            for unexpanded in [
                "{{version}}",
                "{{working_symbol}}",
                "{{blocked_symbol}}",
                "{{waiting_symbol}}",
                "{{unread_symbol}}",
                "{{install_dir}}",
            ] {
                assert!(
                    !combined_hook_artifacts.contains(unexpanded),
                    "Built-in agent '{}' has unexpanded placeholder '{}'",
                    slug,
                    unexpanded
                );
            }

            // 3. Upgrade to v0.2.0 twice and assert byte-for-byte idempotency
            execute_with_profiles(&PluginCommand::Upgrade, &profiles, &expand_ctx, "0.2.0")
                .unwrap();
            assert_eq!(
                agent_plugin_state(slug, &profiles, &expand_ctx, "0.2.0"),
                Some(AgentPluginState::Installed {
                    version: "0.2.0".to_string()
                }),
                "{} should report installed (v0.2.0) after upgrade",
                slug
            );

            let snapshot_after_first_upgrade: BTreeMap<PathBuf, String> = plugin
                .files
                .iter()
                .map(|f| expand_ctx.expand_path(&f.path))
                .chain(
                    plugin
                        .json_patches
                        .iter()
                        .map(|p| expand_ctx.expand_path(&p.path)),
                )
                .chain(
                    plugin
                        .toml_patches
                        .iter()
                        .map(|p| expand_ctx.expand_path(&p.path)),
                )
                .chain(std::iter::once(skill_path.clone()))
                .map(|p| (p.clone(), fs::read_to_string(&p).unwrap()))
                .collect();

            execute_with_profiles(&PluginCommand::Upgrade, &profiles, &expand_ctx, "0.2.0")
                .unwrap();

            for (path, expected_content) in &snapshot_after_first_upgrade {
                let actual_content = fs::read_to_string(path).unwrap();
                assert_eq!(
                    &actual_content,
                    expected_content,
                    "{} upgrade is not idempotent for {}",
                    slug,
                    path.display()
                );
            }

            // 4. Uninstall -> assert clean removal of SKILL.md, files, cleanup_dirs, and patched keys
            execute_with_profiles(
                &PluginCommand::Uninstall {
                    agents: vec![slug.to_string()],
                    agent: None,
                },
                &profiles,
                &expand_ctx,
                "0.2.0",
            )
            .unwrap();

            assert_eq!(
                agent_plugin_state(slug, &profiles, &expand_ctx, "0.2.0"),
                Some(AgentPluginState::NotInstalled),
                "{} should be NotInstalled after uninstall",
                slug
            );
            assert!(!skill_path.exists(), "{} SKILL.md still exists", slug);
            for file_spec in &plugin.files {
                let path = expand_ctx.expand_path(&file_spec.path);
                assert!(
                    !path.exists(),
                    "{} plugin file still exists after uninstall: {}",
                    slug,
                    path.display()
                );
            }
            for dir_spec in &plugin.cleanup_dirs {
                let dir_path = expand_ctx.expand_path(dir_spec);
                assert!(
                    !dir_path.exists(),
                    "{} cleanup_dir still exists after uninstall: {}",
                    slug,
                    dir_path.display()
                );
            }
            for patch in &plugin.json_patches {
                let target_path = expand_ctx.expand_path(&patch.path);
                let raw = fs::read_to_string(&target_path).unwrap();
                assert!(
                    !raw.contains("vignoble"),
                    "{} left vignoble entries in {}: {}",
                    slug,
                    target_path.display(),
                    raw
                );
                let doc: Value = serde_json::from_str(&raw).unwrap();
                assert_eq!(doc["userSetting"], "preserve-me");
                match &patch.op {
                    JsonPatchOp::SetKey { pointer, .. } => {
                        let (_, parents) = pointer.split_last().unwrap();
                        let mut cur = &doc;
                        for seg in parents {
                            cur = &cur[seg];
                        }
                        assert_eq!(cur["userEntry"], true);
                    }
                    JsonPatchOp::UpsertArrayBySubstring { pointer, .. } => {
                        let mut cur = &doc;
                        for seg in pointer {
                            cur = &cur[seg];
                        }
                        let arr = cur.as_array().unwrap();
                        assert_eq!(arr.len(), 1);
                        assert!(serde_json::to_string(&arr[0])
                            .unwrap()
                            .contains("custom-user-hook"));
                    }
                }
            }
            for patch in &plugin.toml_patches {
                let target_path = expand_ctx.expand_path(&patch.path);
                let raw = fs::read_to_string(&target_path).unwrap();
                assert!(
                    !raw.contains("vignoble"),
                    "{} left vignoble entries in {}: {}",
                    slug,
                    target_path.display(),
                    raw
                );
                assert!(raw.contains(r#"user_setting = "preserve-me""#));
                assert!(raw.contains("custom-user-hook"));
            }
        }
    }
}
