# saisonnier

Run autonomous coding-agent tasks across a pool of reusable `cep` worktrees.

## Install

```bash
curl -fsSL https://raw.githubusercontent.com/themouette/vignoble/main/install.sh | bash
```

This installs `vignoble`, `sarment`, `cep`, and `saisonnier` to `~/.local/bin`.

## Quick Start

Run your first `saisonnier` in a Git repository:

```bash
vignoble plugin install       # 1. Install agent skill + status hooks and set default_profile
cep create                    # 2. Add a worktree to the pool
saisonnier enqueue "say hi"   # 3. Enqueue your first task
saisonnier resume             # 4. Attach to the session (or run `vignoble ui` to open the web UI)
```

## Usage

```bash
# Show queued tasks, active workers, and recent multi-turn sessions (with turn counts and attached follow-ups)
saisonnier
saisonnier -s
saisonnier --watch --short
saisonnier --watch --watch-interval 5

# Start an interactive session in tmux and attach immediately (prompt is optional; pass -c / --continue-from to reopen a prior session in place on the same branch, or combine -c with -b <new-branch> to fork a new session)
saisonnier run "Add unit tests for token refresh"
saisonnier run --continue-from <cep|branch|run-id> "Now update the integration tests"
saisonnier run --continue-from <cep|branch|run-id> -b feat/token-tests-v2 "Explore an alternative approach"

# Start or queue an interactive session in the background (-d / --detach, or --hold to stage on hold)
saisonnier run -d -b feat/token-tests --profile claude -m opus -l feature:auth -f task.md

# Enqueue a one-shot autonomous task (`enqueue` or `run --print`)
saisonnier enqueue "Add unit tests for token refresh"
saisonnier enqueue -c <cep|branch|run-id> "Address review feedback on the same branch"

# Enqueue with explicit branch, agent profile, model, labels, or prompt file
saisonnier enqueue -b feat/token-tests --profile claude -m opus -l feature:auth -l depends-on:3,5 -f task.md

# Enqueue a task on hold (skipped by tick until unheld)
saisonnier enqueue --hold -b feat/staged-work "Prepare migration plan"

# Put queued tasks on hold, pause active workers (releasing their cep), or unhold to resume in the same session
saisonnier hold <cep|branch|task-or-run-id>
saisonnier pause --now <cep|branch|run-id>
saisonnier hold -f feature:auth
saisonnier unhold <branch|task-or-run-id>
saisonnier unhold -f feature:auth

# Send a follow-up prompt to a running session (or append a follow-up turn to a finished, failed, or paused session) and wait
saisonnier send <cep|branch|run-id> "Also test expired refresh tokens" --wait

# Wait for target(s), label filter (-f / -l), or active/queued tasks (including attached session follow-ups) to enter blocked (❓), waiting (💬), or finished (--first for first finished)
saisonnier wait [<cep|branch|task-or-run-id>...] [-f <filter>] [--until blocked|waiting|finished] [--first] [--timeout <secs>]

# Edit a queued task in $EDITOR or via flags (or batch-edit by label filter with -f)
saisonnier edit <task-id>
saisonnier edit <task-id> -b feat/new-branch -m sonnet -l +priority:high -l -env:staging -F task.md --hold
saisonnier edit -f feature:auth --base origin/develop
saisonnier edit <task-id> --unhold

# Add, update, or remove key:value labels on a queued task or run receipt (by target or -f filter)
saisonnier label <cep|branch|task-or-run-id> +feature:ui,api -old
saisonnier label -f feature:auth +stage:review -wip

# Filter queued tasks, active workers, and recent runs by attention, unread state, status, label, or hold state
# (filters are applied before --limit truncation; repeated -f flags combine with AND; comma-separated -f key:v1,v2 and --status values match any with OR)
saisonnier --attention
saisonnier --unread
saisonnier --status blocked,waiting,needs-fix
saisonnier --status failed,dirty,crashed -n 10
saisonnier -f feature:auth,ui -f -env:prod
saisonnier list -f feature:auth,ui -f -env:prod
saisonnier list --held
saisonnier list --ready

# View or follow (-f) session or per-turn (-t / --turn <N|turn-id>) logs (rendered as Markdown; pass --raw for plain text)
saisonnier logs -f <cep|branch|run-id>
saisonnier logs --turn 1 <cep|branch|run-id>
saisonnier logs --raw -n 100 <cep|branch|run-id>

# Inspect a queued task or session receipt, cumulative commits, chronological Turns (N) breakdown (with host, repository, and parcelle location), and pending follow-ups
saisonnier inspect <cep|branch|task-or-run-id>

# Resume a past run on its original branch (recreating deleted local branches at end_sha by default) or attach to an active run (streams live logs for active one-shot runs; auto-selects when omitted; detach with Ctrl-\, /detach, or saisonnier detach)
saisonnier resume [<cep|branch|run-id>]
saisonnier attach [<cep|branch|run-id>]
saisonnier resume --detach-holder <run-id>
saisonnier resume --recreate-branch <run-id>
saisonnier resume --detach <run-id>
saisonnier resume -b feat/reopened <run-id>
saisonnier detach

# Cancel queued tasks or stop running workers (auto-stashes and releases the cep by default; pass --no-release / --keep-cep to keep claimed)
saisonnier cancel <cep|branch|task-or-run-id>...
saisonnier cancel --no-release <cep|branch|run-id>
saisonnier cancel -f feature:auth

# Remove finished run receipts and release held ceps (clean --all protects unapplied stashed changes unless --force is passed)
saisonnier clean
saisonnier clean -f feature:auth
saisonnier clean --all
saisonnier clean --all --force
saisonnier rm -a -f feature:auth

# Claim free ceps for queued tasks and reconcile crashed sessions
saisonnier tick

# Target another local or remote parcelle (short name, host key for the current repo, or full name)
saisonnier enqueue -P devbox "Fix auth redirect"
saisonnier enqueue -P web-ui "Fix auth redirect"
saisonnier list -P devbox/web-ui
```

## Configuration

`saisonnier` ships with built-in profiles for **Pi** (`pi`), **Claude Code** (`claude`), **Codex** (`codex`), **OpenCode** (`opencode`), and **Mistral Vibe** (`vibe`). On first interactive run (when `default_profile` is not yet configured in `~/.config/vignoble/config.toml` or `.vignoble.toml`), `saisonnier` and `vignoble plugin install` prompt you to select your default coding agent and persist `default_profile` under `[saisonnier]` in `~/.config/vignoble/config.toml`.

`saisonnier` shares the unified `vignoble` TOML configuration files (`~/.config/vignoble/config.toml`, `~/.config/vignoble/repos/<repo>.toml`, or `.vignoble.toml`):

```toml
[saisonnier]
default_profile = "pi" # pi, claude, codex, opencode, vibe, or a custom profile
default_model = "sonnet"
branch_template = "saisonnier/{run_id}"
base = "origin/main"

[saisonnier.hooks]
pre_run = "echo Starting {run_id} on {cep}"
on_completed = 'saisonnier unhold --no-tick -f "depends-on:$SAISONNIER_RUN_ID" || true'
on_failed = ["notify-send", "Saisonnier failed", "{run_id} ({status})"]
post_run = "echo Finished {run_id} ({status})"

[saisonnier.profiles.pi]
model = "opus"

[saisonnier.profiles.pi.env]
PI_AUTOMODE_SETTINGS_JSON = '{"enabled":true,"worktree":"{path}","branch":"{branch}","base":"{base}"}'

[saisonnier.profiles.custom-agent]
display_name = "Custom Agent"
run = 'custom-agent --headless ${SAISONNIER_MODEL:+--model "$SAISONNIER_MODEL"} "$SAISONNIER_PROMPT" > "$SAISONNIER_SESSION_PATH"'
interactive = 'custom-agent ${SAISONNIER_MODEL:+--model "$SAISONNIER_MODEL"} ${SAISONNIER_PROMPT:+"$SAISONNIER_PROMPT"}'
resume = 'custom-agent --resume "$SAISONNIER_SESSION_ID" ${SAISONNIER_MODEL:+--model "$SAISONNIER_MODEL"} ${SAISONNIER_PROMPT:+"$SAISONNIER_PROMPT"}'
session_file = "{session_path}"

[parcelle."work/web-ui"]
path = "~/work/web-ui"

[parcelle."devbox/web-ui"]
host = "user@devbox"
path = "projects/web-ui"
```

`[saisonnier.profiles.<name>.env]` entries merge key-by-key across cascading configuration files without clearing the profile's built-in `run`, `interactive`, `resume`, `session_file`, `model`, or default `env` settings (such as `PI_CLIPBOARD_OSC52 = "1"` on `pi`). Environment values support `{run_id}`, `{prompt_file}`, `{branch}`, `{base}`, `{cep}`, `{path}`, `{session_path}`, `{session_id}`, and `{model}` placeholders, so you can scope settings like `PI_AUTOMODE_SETTINGS_JSON` strictly to `saisonnier` workers without redefining `profiles.pi.run`. Managed `tmux -L vignoble` sessions automatically configure `extended-keys on` (`csi-u`), `set-clipboard on`, `allow-passthrough on`, and `terminal-features` (`*:clipboard`, `xterm-kitty:extkeys`, `screen*:extkeys`, `tmux*:extkeys`) so modified keys and OSC 52 clipboard copies pass through to your attached terminal.

## Turn Location

Each recorded session turn (`RunTurn` in `<git-common-dir>/vignoble/runs/<run-id>.json`) records where it ran:

- `repo_key` — Computed on the machine running the turn from its `origin` remote URL (`<host>/<owner>/<name>`, or the repository directory name when no remote URL is configured).
- `host_key` and `parcelle` — When a command is dispatched with `-P <parcelle>` or from `vignoble ui`, `saisonnier` and `vignoble` forward the caller's parcelle name and host key to the remote command via `VIGNOBLE_PARCELLE` and `VIGNOBLE_HOST_KEY`. Turns started directly on a machine without `-P` record `host_key = "local"` and no `parcelle`.

`saisonnier inspect` and the `vignoble ui` turn selector and receipt metadata display the recorded host, repository, and parcelle for each turn (omitted for turns recorded before this metadata existed).


