use anyhow::{bail, Context, Result};
use clap::{Subcommand, ValueEnum};
use cli_core::ui::{
    color_str, AGENT_BLOCKED_SYMBOL, AGENT_WAITING_SYMBOL, AGENT_WORKING_SYMBOL, GREEN_TICK_SYMBOL,
    RED_CROSS_SYMBOL,
};
use dialoguer::{console::Term, theme::ColorfulTheme, MultiSelect};
pub use saisonnier::agent::BuiltInAgent as AgentSlug;
use serde_json::{json, Value};
use std::{
    env, fs,
    io::IsTerminal,
    path::{Path, PathBuf},
};

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum AgentTarget {
    Pi,
    Claude,
    All,
}

#[derive(Subcommand, Debug, Clone)]
pub enum PluginCommand {
    /// Install vignoble skill and activity hooks for coding agents (interactive picker when omitted)
    Install {
        /// Agent names: claude, pi, or all (omit for interactive picker)
        agents: Vec<String>,

        /// Target coding agent
        #[arg(long, value_enum)]
        agent: Option<AgentTarget>,
    },
    /// Upgrade already-installed agent plugins and skills to match the current version
    Upgrade,
    /// Remove vignoble skill and activity hooks from coding agents (interactive picker when omitted)
    Uninstall {
        /// Agent names: claude, pi, or all (omit for interactive picker)
        agents: Vec<String>,

        /// Target coding agent
        #[arg(long, value_enum)]
        agent: Option<AgentTarget>,
    },
    /// Show installation status for each supported coding agent
    Status,
}

pub fn parse_agent_args(
    agents: &[String],
    flag_agent: Option<AgentTarget>,
) -> Result<Vec<AgentSlug>> {
    let mut resolved = Vec::new();
    let mut push_unique = |slug: AgentSlug| {
        if !resolved.contains(&slug) {
            resolved.push(slug);
        }
    };

    if let Some(target) = flag_agent {
        match target {
            AgentTarget::Claude => push_unique(AgentSlug::Claude),
            AgentTarget::Pi => push_unique(AgentSlug::Pi),
            AgentTarget::All => {
                for &s in AgentSlug::ALL {
                    push_unique(s);
                }
            }
        }
    }

    for arg in agents {
        if arg.eq_ignore_ascii_case("all") {
            for &s in AgentSlug::ALL {
                push_unique(s);
            }
        } else if let Some(slug) = AgentSlug::from_slug(arg) {
            push_unique(slug);
        } else {
            let valid: Vec<&str> = AgentSlug::ALL
                .iter()
                .map(|a| a.slug())
                .chain(std::iter::once("all"))
                .collect();
            bail!(
                "Unknown agent '{}'. Valid agents: {}",
                arg,
                valid.join(", ")
            );
        }
    }

    Ok(resolved)
}

fn resolve_agents_or_pick(
    agents: &[String],
    flag_agent: Option<AgentTarget>,
    paths: &PluginPaths,
    prompt: &str,
    subcommand_usage: &str,
) -> Result<Vec<AgentSlug>> {
    let parsed = parse_agent_args(agents, flag_agent)?;
    if !parsed.is_empty() {
        return Ok(parsed);
    }

    if !std::io::stdin().is_terminal() {
        bail!(
            "No agents specified. Run interactively or pass agent names: {}",
            subcommand_usage
        );
    }

    show_agent_picker(paths, prompt)
}

fn show_agent_picker(paths: &PluginPaths, prompt: &str) -> Result<Vec<AgentSlug>> {
    let all = AgentSlug::ALL;

    let items: Vec<String> = all
        .iter()
        .map(|&slug| {
            if is_agent_installed(slug, paths) {
                format!("{} (installed)", slug.display_name())
            } else {
                slug.display_name().to_string()
            }
        })
        .collect();

    let defaults: Vec<bool> = all
        .iter()
        .map(|&slug| is_agent_installed(slug, paths))
        .collect();

    let selections = MultiSelect::with_theme(&ColorfulTheme::default())
        .with_prompt(prompt)
        .items(&items)
        .defaults(&defaults)
        .interact_on_opt(&Term::stderr())
        .context("Failed to display agent selection menu")?;

    match selections {
        Some(idxs) if !idxs.is_empty() => Ok(idxs.into_iter().map(|i| all[i]).collect()),
        _ => {
            eprintln!("No agents selected.");
            Ok(Vec::new())
        }
    }
}

#[derive(Debug, Clone)]
pub struct PluginPaths {
    pub pi_agent_dir: PathBuf,
    pub claude_plugin_dir: PathBuf,
    pub claude_settings_path: PathBuf,
}

impl PluginPaths {
    pub fn from_env() -> Result<Self> {
        let home = dirs::home_dir().context("Could not resolve home directory")?;
        let pi_agent_dir = env::var("PI_CODING_AGENT_DIR")
            .ok()
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        Ok(Self::from_home(&home, pi_agent_dir))
    }

    pub fn from_home(home: &Path, pi_agent_dir_override: Option<PathBuf>) -> Self {
        let pi_agent_dir = pi_agent_dir_override.unwrap_or_else(|| home.join(".pi").join("agent"));
        let claude_plugin_dir = home
            .join(".local")
            .join("share")
            .join("vignoble")
            .join("claude-plugin");
        let claude_settings_path = home.join(".claude").join("settings.json");

        Self {
            pi_agent_dir,
            claude_plugin_dir,
            claude_settings_path,
        }
    }

    pub fn pi_skill_path(&self) -> PathBuf {
        self.pi_agent_dir
            .join("skills")
            .join("vignoble")
            .join("SKILL.md")
    }

    pub fn pi_extension_path(&self) -> PathBuf {
        self.pi_agent_dir.join("extensions").join("vignoble.ts")
    }

    pub fn claude_skill_path(&self) -> PathBuf {
        self.claude_plugin_dir
            .join("skills")
            .join("vignoble")
            .join("SKILL.md")
    }
}

pub fn render_skill_md(version: &str) -> String {
    format!(
        r#"---
name: vignoble
description: "Use when managing git worktrees with cep, inspecting and cleaning branch workflow stages with sarment, or running autonomous tasks with saisonnier."
version: {version}
---

# Vignoble Git Workflow Suite (`cep`, `sarment`, and `saisonnier`)

## Worktree Pool Management (`cep`)

`cep` manages a pool of long-living, reusable git worktrees named after French grape varieties (`merlot`, `syrah`, `pinot`, `gamay`, `chenin`, `chardonnay`, etc.).

- **List worktrees:** `cep` or `cep list` (shows `@` current worktree, checked-out branch or `(detached)`, lock state, and `{working}` / `{blocked}` / `{waiting}` agent status).
- **Create a pooled worktree:** `cep create [name]` (defaults to detached `HEAD` and a random grape variety name).
- **Claim an available worktree for exclusive work:** `cep claim [target] -b <branch> -m "<reason>" [--create]`
- **Detach HEAD while keeping claim lock:** `cep detach [target]`
- **Release worktree back to the pool:** `cep release [target] [--no-tick]` (detaches `HEAD`, unlocks the worktree, and triggers `saisonnier tick` unless `--no-tick` or `--keep-branch` is passed).
- **Remove one or more worktrees:** `cep rm <target>...` (pass `-f` to force-remove claimed or dirty worktrees).
- **Target resolution precedence:** `1. short name` > `2. checked-out branch` > `3. filesystem path`.
- **Managed `saisonnier` sessions (`VIGNOBLE_SAISONNIER=1`):** When `VIGNOBLE_SAISONNIER=1` is set in the environment, do **not** run `cep claim`, `cep detach`, or `cep release`. `saisonnier` manages the worktree lifecycle automatically and blocks those commands.

## Branch Stage Status and Pruning (`sarment`)

- **Show branch progression across stages (`dev`, `staging`, `preprod`, `prod`):** `sarment` (or `sarment -u` to skip fetch).
- **List branches in a stage:** `sarment list <stage>`
- **Delete merged local branches in a stage (skips branches checked out in any worktree):** `sarment clean <stage>`
- **Delete one or more local branches by name (skips branches checked out in any worktree):** `sarment rm <branch>...` (pass `-f` to force-delete unmerged branches).

## Autonomous Task Queue & Workers (`saisonnier`)

- **Show queued tasks, active workers, and recent runs:** `saisonnier` (or `saisonnier list [-l <label-filter>] [--held | --ready] [--json]`; marks unread runs with `{unread}`, held tasks with `⏸`, and zero-commit runs with `{waiting}` `no_changes`).
- **Start an interactive session in a pooled worktree:** `saisonnier run [-d] [-b <branch>] [--base <ref>] [--profile <name>] [-m <model>] [-l <key:value>] [-H|--hold] ["<prompt>"]` (pass `--print` for one-shot autonomous mode).
- **Enqueue a task onto the pool:** `saisonnier enqueue [-b <branch>] [--base <ref>] [--profile <name>] [-m <model>] [-l <key:value>] [-H|--hold] "<prompt>"` (or `-f <file>`).
- **Hold or unhold queued tasks:** `saisonnier hold [<target>...] [-l <label-filter>]` and `saisonnier unhold [<target>...] [-l <label-filter>] [--no-tick]`.
- **Send a prompt to an active session:** `saisonnier send [-w] [--until <blocked|waiting|finished>] <cep|branch|run-id> "<prompt>"` (alias: `saisonnier prompt`).
- **Wait for a worker to request input or finish:** `saisonnier wait [--until <blocked|waiting|finished>] [--timeout <secs>] [--json] [<cep|branch|run-id>]`
- **Edit a queued task:** `saisonnier edit <task-id>` (`$EDITOR` or `-p` / `-f` / `-b` / `--base` / `--profile` / `-m` / `-l` / `--hold` / `--unhold`).
- **Add, update, or remove labels on a task or run:** `saisonnier label <cep|branch|task-or-run-id> <spec>...` (supports `key:value`, `+key:value`, `-key:value`, `-key`).
- **View or follow logs:** `saisonnier logs [-f] [-n <lines>] [--raw] <cep|branch|run-id>`
- **Inspect a task or run receipt:** `saisonnier inspect <cep|branch|task-or-run-id>`
- **Resume a past run or attach to an active run interactively:** `saisonnier resume [-m <model>] [-b <branch>] [--recreate-branch] [--detach] [--inline] [<cep|branch|run-id>]` (alias: `saisonnier attach`)
- **Detach from an attached saisonnier tmux session (keep running):** `/detach`, `Ctrl-\`, or `saisonnier detach`
- **Cancel a queued task or active worker:** `saisonnier cancel <cep|branch|task-or-run-id>`
- **Clean finished run receipts and release held ceps:** `saisonnier clean [<run-id>...] [--all]`
"#,
        working = AGENT_WORKING_SYMBOL,
        blocked = AGENT_BLOCKED_SYMBOL,
        waiting = AGENT_WAITING_SYMBOL,
        unread = cli_core::ui::RUN_UNREAD_SYMBOL,
    )
}

pub fn render_pi_extension() -> String {
    format!(
        r#"import type {{ ExtensionAPI }} from "@earendil-works/pi-coding-agent";

export default function (pi: ExtensionAPI) {{
  pi.on("agent_start", async (_event, ctx) => {{
    try {{
      await pi.exec("vignoble", ["agent-state", "set", "{working}"], {{ cwd: ctx.cwd }});
    }} catch {{
      // Ignore errors outside git repositories
    }}
  }});

  pi.on("ui_prompt_start", async (_event, ctx) => {{
    try {{
      await pi.exec("vignoble", ["agent-state", "set", "{blocked}"], {{ cwd: ctx.cwd }});
    }} catch {{
      // Ignore errors outside git repositories
    }}
  }});

  pi.on("ui_prompt_end", async (_event, ctx) => {{
    try {{
      await pi.exec("vignoble", ["agent-state", "set", "{working}"], {{ cwd: ctx.cwd }});
    }} catch {{
      // Ignore errors outside git repositories
    }}
  }});

  pi.on("agent_settled", async (_event, ctx) => {{
    try {{
      await pi.exec("vignoble", ["agent-state", "set", "{waiting}"], {{ cwd: ctx.cwd }});
    }} catch {{
      // Ignore errors outside git repositories
    }}
  }});

  pi.on("session_shutdown", async (_event, ctx) => {{
    try {{
      await pi.exec("vignoble", ["agent-state", "clear"], {{ cwd: ctx.cwd }});
    }} catch {{
      // Ignore errors outside git repositories
    }}
  }});

  if (process.env.VIGNOBLE_SAISONNIER === "1") {{
    pi.registerCommand("detach", {{
      description: "Detach from the current saisonnier tmux session (keep worker running)",
      handler: async (_args, ctx) => {{
        try {{
          await pi.exec("saisonnier", ["detach"], {{ cwd: ctx.cwd }});
        }} catch {{
          const socket = process.env.VIGNOBLE_TMUX_SOCKET?.trim() || "vignoble";
          const tmuxSocket = process.env.TMUX?.split(",")[0]?.trim().split("/").pop();
          if (!tmuxSocket || tmuxSocket === socket) {{
            await pi.exec("tmux", ["-L", socket, "detach-client"], {{ cwd: ctx.cwd }});
          }}
        }}
      }},
    }});
  }}
}}
"#,
        working = AGENT_WORKING_SYMBOL,
        blocked = AGENT_BLOCKED_SYMBOL,
        waiting = AGENT_WAITING_SYMBOL,
    )
}

fn render_claude_marketplace_json(version: &str) -> String {
    serde_json::to_string_pretty(&json!({
        "name": "vignoble-local",
        "version": version,
        "description": "Local marketplace for vignoble git workflow suite",
        "plugins": [
            {
                "name": "vignoble",
                "source": ".",
                "version": version,
                "description": "Vignoble (cep, sarment & saisonnier) worktree, branch, and autonomous worker workflow integration"
            }
        ]
    }))
    .unwrap()
}

fn render_claude_plugin_json(version: &str) -> String {
    serde_json::to_string_pretty(&json!({
        "name": "vignoble",
        "version": version,
        "description": "Vignoble (cep, sarment & saisonnier) worktree, branch, and autonomous worker workflow integration"
    }))
    .unwrap()
}

fn render_claude_hooks_json() -> String {
    let set_working = format!(
        "vignoble agent-state set \"{}\" || true",
        AGENT_WORKING_SYMBOL
    );
    let set_blocked = format!(
        "vignoble agent-state set \"{}\" || true",
        AGENT_BLOCKED_SYMBOL
    );
    let set_waiting = format!(
        "vignoble agent-state set \"{}\" || true",
        AGENT_WAITING_SYMBOL
    );
    serde_json::to_string_pretty(&json!({
        "hooks": {
            "UserPromptSubmit": [
                {
                    "hooks": [
                        {
                            "type": "command",
                            "command": set_working
                        }
                    ]
                }
            ],
            "Notification": [
                {
                    "hooks": [
                        {
                            "type": "command",
                            "command": set_blocked
                        }
                    ]
                }
            ],
            "PermissionRequest": [
                {
                    "hooks": [
                        {
                            "type": "command",
                            "command": set_blocked
                        }
                    ]
                }
            ],
            "Stop": [
                {
                    "hooks": [
                        {
                            "type": "command",
                            "command": set_waiting
                        }
                    ]
                }
            ],
            "SessionEnd": [
                {
                    "hooks": [
                        {
                            "type": "command",
                            "command": "vignoble agent-state clear || true"
                        }
                    ]
                }
            ]
        }
    }))
    .unwrap()
}

pub fn execute(cmd: &PluginCommand, version: &str) -> Result<()> {
    let paths = PluginPaths::from_env()?;
    execute_with_paths(cmd, &paths, version)
}

pub fn execute_with_paths(cmd: &PluginCommand, paths: &PluginPaths, version: &str) -> Result<()> {
    match cmd {
        PluginCommand::Install { agents, agent } => {
            let selected = resolve_agents_or_pick(
                agents,
                *agent,
                paths,
                "Select agents to install (Space to toggle, Enter to confirm)",
                "vignoble plugin install claude pi",
            )?;
            for slug in selected {
                install_agent(slug, paths, version)?;
                println!(
                    "{}Installed vignoble plugin for {} ({})",
                    color_str(GREEN_TICK_SYMBOL, "green"),
                    slug.display_name(),
                    agent_install_dir(slug, paths).display()
                );
            }
            Ok(())
        }
        PluginCommand::Upgrade => {
            let upgraded = upgrade_installed_with_paths(paths, version)?;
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
                *agent,
                paths,
                "Select agents to uninstall (Space to toggle, Enter to confirm)",
                "vignoble plugin uninstall claude pi",
            )?;
            for slug in selected {
                uninstall_agent(slug, paths)?;
                println!(
                    "{}Removed vignoble plugin from {}",
                    color_str(GREEN_TICK_SYMBOL, "green"),
                    slug.display_name()
                );
            }
            Ok(())
        }
        PluginCommand::Status => {
            print_status(paths, version);
            Ok(())
        }
    }
}

pub fn upgrade_installed(version: &str) -> Result<Vec<&'static str>> {
    let paths = PluginPaths::from_env()?;
    upgrade_installed_with_paths(&paths, version)
}

pub fn upgrade_installed_with_paths(
    paths: &PluginPaths,
    version: &str,
) -> Result<Vec<&'static str>> {
    let mut upgraded = Vec::new();
    for &slug in AgentSlug::ALL {
        if is_agent_installed(slug, paths) {
            install_agent(slug, paths, version)?;
            upgraded.push(slug.display_name());
        }
    }
    Ok(upgraded)
}

pub fn is_agent_installed(slug: AgentSlug, paths: &PluginPaths) -> bool {
    match slug {
        AgentSlug::Pi => is_pi_installed(paths),
        AgentSlug::Claude => is_claude_installed(paths),
    }
}

pub fn agent_skill_path(slug: AgentSlug, paths: &PluginPaths) -> PathBuf {
    match slug {
        AgentSlug::Pi => paths.pi_skill_path(),
        AgentSlug::Claude => paths.claude_skill_path(),
    }
}

pub fn agent_install_dir(slug: AgentSlug, paths: &PluginPaths) -> &Path {
    match slug {
        AgentSlug::Pi => &paths.pi_agent_dir,
        AgentSlug::Claude => &paths.claude_plugin_dir,
    }
}

fn install_agent(slug: AgentSlug, paths: &PluginPaths, version: &str) -> Result<()> {
    match slug {
        AgentSlug::Pi => install_pi(paths, version),
        AgentSlug::Claude => install_claude(paths, version),
    }
}

fn uninstall_agent(slug: AgentSlug, paths: &PluginPaths) -> Result<()> {
    match slug {
        AgentSlug::Pi => uninstall_pi(paths),
        AgentSlug::Claude => uninstall_claude(paths),
    }
}

pub fn is_pi_installed(paths: &PluginPaths) -> bool {
    paths.pi_skill_path().is_file() || paths.pi_extension_path().is_file()
}

pub fn is_claude_installed(paths: &PluginPaths) -> bool {
    paths.claude_skill_path().is_file()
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

fn install_pi(paths: &PluginPaths, version: &str) -> Result<()> {
    let skill_path = paths.pi_skill_path();
    if let Some(parent) = skill_path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&skill_path, render_skill_md(version))?;

    let ext_path = paths.pi_extension_path();
    if let Some(parent) = ext_path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&ext_path, render_pi_extension())?;
    Ok(())
}

fn uninstall_pi(paths: &PluginPaths) -> Result<()> {
    let skill_dir = paths.pi_agent_dir.join("skills").join("vignoble");
    if skill_dir.exists() {
        fs::remove_dir_all(&skill_dir)?;
    }
    let ext_path = paths.pi_extension_path();
    if ext_path.exists() {
        fs::remove_file(&ext_path)?;
    }
    Ok(())
}

fn render_claude_detach_command_md() -> &'static str {
    "---\ndescription: Detach from the current attached saisonnier tmux session while keeping the worker running\n---\n\nRun `!saisonnier detach` (or press `Ctrl-\\`) to detach from the current `saisonnier` `tmux` session without stopping the agent.\n"
}

fn install_claude(paths: &PluginPaths, version: &str) -> Result<()> {
    let meta_dir = paths.claude_plugin_dir.join(".claude-plugin");
    let skill_dir = paths.claude_plugin_dir.join("skills").join("vignoble");
    let commands_dir = paths.claude_plugin_dir.join("commands");
    let hooks_dir = paths.claude_plugin_dir.join("hooks");

    fs::create_dir_all(&meta_dir)?;
    fs::create_dir_all(&skill_dir)?;
    fs::create_dir_all(&commands_dir)?;
    fs::create_dir_all(&hooks_dir)?;

    fs::write(
        meta_dir.join("marketplace.json"),
        render_claude_marketplace_json(version),
    )?;
    fs::write(
        meta_dir.join("plugin.json"),
        render_claude_plugin_json(version),
    )?;
    fs::write(skill_dir.join("SKILL.md"), render_skill_md(version))?;
    fs::write(
        commands_dir.join("detach.md"),
        render_claude_detach_command_md(),
    )?;
    fs::write(hooks_dir.join("hooks.json"), render_claude_hooks_json())?;

    let mut settings = read_claude_settings(&paths.claude_settings_path)?;
    let obj = settings
        .as_object_mut()
        .context("~/.claude/settings.json root must be a JSON object")?;

    let enabled = obj
        .entry("enabledPlugins")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .context("enabledPlugins in ~/.claude/settings.json must be an object")?;
    enabled.insert("vignoble@vignoble-local".to_string(), json!(true));

    let marketplaces = obj
        .entry("extraKnownMarketplaces")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .context("extraKnownMarketplaces in ~/.claude/settings.json must be an object")?;
    marketplaces.insert(
        "vignoble-local".to_string(),
        json!({
            "source": {
                "source": "directory",
                "path": paths.claude_plugin_dir.to_string_lossy()
            }
        }),
    );

    if let Some(parent) = paths.claude_settings_path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(
        &paths.claude_settings_path,
        serde_json::to_string_pretty(&settings)?,
    )?;

    Ok(())
}

fn uninstall_claude(paths: &PluginPaths) -> Result<()> {
    if paths.claude_plugin_dir.exists() {
        fs::remove_dir_all(&paths.claude_plugin_dir)?;
    }

    if paths.claude_settings_path.is_file() {
        let mut settings = read_claude_settings(&paths.claude_settings_path)?;
        if let Some(obj) = settings.as_object_mut() {
            if let Some(enabled) = obj.get_mut("enabledPlugins").and_then(Value::as_object_mut) {
                enabled.remove("vignoble@vignoble-local");
            }
            if let Some(marketplaces) = obj
                .get_mut("extraKnownMarketplaces")
                .and_then(Value::as_object_mut)
            {
                marketplaces.remove("vignoble-local");
            }
        }
        fs::write(
            &paths.claude_settings_path,
            serde_json::to_string_pretty(&settings)?,
        )?;
    }

    Ok(())
}

fn read_claude_settings(path: &Path) -> Result<Value> {
    if !path.is_file() {
        return Ok(json!({}));
    }
    let raw = fs::read_to_string(path)?;
    if raw.trim().is_empty() {
        return Ok(json!({}));
    }
    let parsed: Value = serde_json::from_str(&raw)
        .with_context(|| format!("Failed to parse JSON in {}", path.display()))?;
    Ok(parsed)
}

fn print_status(paths: &PluginPaths, current_version: &str) {
    for &slug in AgentSlug::ALL {
        let skill_path = agent_skill_path(slug, paths);
        if let Some(v) = installed_skill_version(&skill_path) {
            let state = if v == current_version {
                color_str(&format!("installed (v{})", v), "green")
            } else {
                color_str(
                    &format!("outdated (v{}, current: v{})", v, current_version),
                    "orange",
                )
            };
            println!(
                "{}{}: {} ({})",
                color_str(GREEN_TICK_SYMBOL, "green"),
                slug.display_name(),
                state,
                agent_install_dir(slug, paths).display()
            );
        } else {
            println!(
                "{}{}: {}",
                color_str(RED_CROSS_SYMBOL, "red"),
                slug.display_name(),
                color_str("not installed", "grey")
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_plugin_install_upgrade_and_uninstall_preserves_claude_settings() {
        let tmp = tempdir().unwrap();
        let paths = PluginPaths::from_home(tmp.path(), None);

        // Pre-populate ~/.claude/settings.json with existing user config
        fs::create_dir_all(paths.claude_settings_path.parent().unwrap()).unwrap();
        fs::write(
            &paths.claude_settings_path,
            r#"{"theme": "dark", "enabledPlugins": {"other@plugin": true}}"#,
        )
        .unwrap();

        execute_with_paths(
            &PluginCommand::Install {
                agents: vec!["claude".to_string(), "pi".to_string()],
                agent: None,
            },
            &paths,
            "0.1.0",
        )
        .unwrap();

        assert!(paths.pi_skill_path().is_file());
        assert!(paths.pi_extension_path().is_file());
        assert!(paths.claude_skill_path().is_file());
        assert!(paths.claude_plugin_dir.join("commands/detach.md").is_file());
        let pi_ext = fs::read_to_string(paths.pi_extension_path()).unwrap();
        assert!(pi_ext.contains(r#"process.env.VIGNOBLE_SAISONNIER === "1""#));
        assert!(pi_ext.contains(r#"pi.registerCommand("detach""#));
        assert!(pi_ext.contains("VIGNOBLE_TMUX_SOCKET"));
        let skill_md = fs::read_to_string(paths.claude_skill_path()).unwrap();
        assert!(skill_md.contains("saisonnier run"));
        assert!(skill_md.contains("saisonnier send"));
        assert!(skill_md.contains("saisonnier wait"));
        assert!(skill_md.contains("/detach"));
        assert!(skill_md.contains("saisonnier detach"));
        assert_eq!(
            installed_skill_version(&paths.pi_skill_path()).as_deref(),
            Some("0.1.0")
        );

        let settings: Value =
            serde_json::from_str(&fs::read_to_string(&paths.claude_settings_path).unwrap())
                .unwrap();
        assert_eq!(settings["theme"], "dark");
        assert_eq!(settings["enabledPlugins"]["other@plugin"], true);
        assert_eq!(settings["enabledPlugins"]["vignoble@vignoble-local"], true);

        // Upgrade installed plugins to 0.2.0
        let upgraded = upgrade_installed_with_paths(&paths, "0.2.0").unwrap();
        assert_eq!(upgraded, vec!["Pi", "Claude Code"]);
        assert_eq!(
            installed_skill_version(&paths.pi_skill_path()).as_deref(),
            Some("0.2.0")
        );
        assert_eq!(
            installed_skill_version(&paths.claude_skill_path()).as_deref(),
            Some("0.2.0")
        );

        // Uninstall all
        execute_with_paths(
            &PluginCommand::Uninstall {
                agents: vec!["all".to_string()],
                agent: None,
            },
            &paths,
            "0.2.0",
        )
        .unwrap();

        assert!(!paths.pi_skill_path().exists());
        assert!(!paths.pi_extension_path().exists());
        assert!(!paths.claude_plugin_dir.exists());

        let settings_after: Value =
            serde_json::from_str(&fs::read_to_string(&paths.claude_settings_path).unwrap())
                .unwrap();
        assert_eq!(settings_after["theme"], "dark");
        assert_eq!(settings_after["enabledPlugins"]["other@plugin"], true);
        assert!(settings_after["enabledPlugins"]
            .get("vignoble@vignoble-local")
            .is_none());
    }

    #[test]
    fn test_parse_agent_args_validates_and_deduplicates() {
        assert_eq!(
            parse_agent_args(&["pi".to_string()], None).unwrap(),
            vec![AgentSlug::Pi]
        );
        assert_eq!(
            parse_agent_args(&["claude".to_string(), "PI".to_string()], None).unwrap(),
            vec![AgentSlug::Claude, AgentSlug::Pi]
        );
        assert_eq!(
            parse_agent_args(&["all".to_string()], None).unwrap(),
            vec![AgentSlug::Pi, AgentSlug::Claude]
        );
        assert!(parse_agent_args(&["unknown".to_string()], None).is_err());
    }
}
