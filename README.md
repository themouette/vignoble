# vignoble 🍇

A fast, Git-native workflow suite for managing long-living worktree pools (**`cep`**), branch stage progression (**`sarment`**), autonomous coding-agent workers (**`saisonnier`**), and registered local and remote repositories (*parcelles*) (**`vignoble`**).

- **`vignoble`**: Multi-repository *parcelle* manager (`list`, `plant`, `uproot`, `visit`, `ui`), suite manager (`update`, `postinstall`, `shell-init`, `plugin`), and single multicall binary for the suite
- **`cep`**: Long-living, reusable worktrees named after French grape varieties (*cépages*) with claim/release exclusivity and cross-parcelle (`-P <parcelle>` / `<parcelle>:<cep>`) support
- **`sarment`**: Branch sync status and stage waterfall (`dev` → `staging` → `preprod` → `prod`) with safe cleanup
- **`saisonnier`**: Self-draining autonomous task queue running configured coding agents across your `cep` pool

## Install

```bash
curl -fsSL https://raw.githubusercontent.com/themouette/vignoble/main/install.sh | bash
```

Enable `cep cd` / `cep claim` and `vignoble visit` navigation and tab completions (including `<parcelle>:<cep>` for local parcelles and remote parcelles with a live SSH ControlMaster connection) in your shell (`~/.zshrc` or `~/.bashrc`):

```bash
eval "$(vignoble shell-init --with-completion)"
```

## Quick Start

Run your first `saisonnier` in a Git repository:

```bash
vignoble plugin install       # 1. Install agent skill + status hooks and set default_profile

# Create a worktree if you do not already have one
cep create                    # 2. Add a worktree to the pool
cep ls

# Create your first async worker
saisonnier enqueue "say hi"   # 3. Enqueue your first task

# monitor your worker
saisonnier ls
saisonnier logs -f <your saisonnier run id, branch or worktree>

# attach the sessions and make it interactive
saisonnier resume             # 4. Attach to the session (or run `vignoble ui` to open the web UI)

# Launch the ui to have a view on what is happening
vignoble ui
```

### `cep` — Long-Living Worktrees

```bash
cep                           # List all worktrees (including detached/unclaimed)
cep list -P web-ui            # List worktrees in another local or remote parcelle (-P <host> picks the current repo on <host>)
cep create                    # Create a detached worktree with a random grape name (e.g. 'syrah')
cep claim -b feat/auth        # Claim a free worktree and check out 'feat/auth'
cep claim --create -P devbox  # Claim or create a worktree on a local or remote parcelle (e.g. -P devbox or -P devbox/web-ui)
cep cd syrah                  # Jump by worktree name, branch name, path, '-', or '<parcelle>[:<cep>]'
cep detach                    # Detach HEAD to free the branch while keeping your claim
cep release                   # Detach HEAD, unlock the worktree, and trigger `saisonnier tick` (pass --no-tick to skip)
cep release --no-tick devbox/web-ui:syrah # Release a cep on a local or remote parcelle
cep main [--enable|--disable] [-P <parcelle>] # View or toggle main worktree pool fallback (cep.use-main-worktree)
cep rm syrah merlot           # Remove one or more worktrees
```

### `sarment` — Branch Stages & Cleanup

```bash
sarment                       # Fetch and show local branches grouped by stage (dev/staging/preprod/prod)
sarment -u                    # Skip fetch
sarment --squash              # Include squash-merged PR detection
sarment ls prod               # List branch names in a stage
sarment clean prod            # Delete branches merged in prod (skips branches checked out in any cep)
sarment rm feat/a feat/b      # Delete one or more local branches (skips branches checked out in any cep)
```

### `saisonnier` — Autonomous Workers

```bash
# Task & Queue Management
saisonnier [-s] [-w] [--attention] [-u] [--status <status>] [-f <filter>] # Show queued tasks, active workers, and recent multi-turn sessions (with attached follow-ups)
saisonnier -s -w                              # Live-watch a compact priority-ordered summary in-place (--watch-interval <secs>, default 10s)
saisonnier --attention                        # Show only items needing user input or action (alias: --needs-attention; -u / --unread for unread runs)
saisonnier --status blocked,waiting,needs-fix # Filter by status (running, working, blocked, waiting, paused, completed, no_changes, dirty, failed, crashed, cancelled, queued, ready, held, needs_fix)
saisonnier run [-c <target>] ["Add token refresh tests"] # Start an interactive worker or continue a session in place (-c -b <new-branch> to fork)
saisonnier enqueue "Add token refresh tests"  # Queue an autonomous task and drain onto a free cep
saisonnier enqueue -c <target> "Address review" # Continue an existing session in place on its branch (or pass -b <new-branch> to fork)
saisonnier enqueue -m opus "Fix flaky test"   # Queue a task with a specific model override
saisonnier enqueue -l feature:auth "Add SSO"  # Queue a task with key:value labels (filter with 'saisonnier list -f feature:auth,sso')
saisonnier enqueue --hold "Staged follow-up"  # Queue a task on hold (release with 'saisonnier unhold <target>')
saisonnier hold [<cep|branch|id>...] [--now]  # Put queued tasks on hold or pause running workers and release their ceps (alias: pause)
saisonnier unhold [<branch|id>...]            # Release hold on queued or paused tasks and trigger tick
saisonnier label [<id>...] [-f <filter>] +env:staging,prod -old # Add or remove key:value labels on tasks or runs
saisonnier edit [<task-id>] [-f <filter>]     # Edit a queued task in $EDITOR (or via -t/-p/-F/-b/--base/--profile/-m/-l/--hold/--unhold)
saisonnier cancel [<cep|branch|id>...] [-f <filter>] [--no-release] # Remove queued/follow-up tasks or stop active workers and release their ceps (--keep-cep to keep claimed)
saisonnier clean [<run-id>...] [-a] [--force] [-f <filter>] # Remove finished run receipts (and all turn artifacts) and release held ceps (aliases: rm, prune)

# Worker & Run Execution
saisonnier resume [<cep|branch|run-id>]       # Attach to a live worker (or follow live logs for an active one-shot run) or reopen a past session on its original branch (alias: attach; --detach-holder / --detach / -b <branch>)
saisonnier detach                             # Detach from the current saisonnier tmux viewport (or press Ctrl-\ / type /detach)
saisonnier send <target> "Update tests too"   # Send a prompt to a live worker or append a follow-up turn to a stopped session (pass -w to wait)
saisonnier wait [<target>...] [-f <filter>]   # Wait until matched queued/active/follow-up tasks need input (❓/💬) or finish (--first for first finished)
saisonnier logs -f [-t <turn>] <cep|branch|run-id> # View or follow (-f) session or per-turn (-t / --turn <N|turn-id>) output logs (pass --raw to disable Markdown)
saisonnier inspect <cep|branch|id>            # Inspect a task or session receipt, cumulative commits, Turns (N) breakdown, and pending follow-ups
saisonnier tick                               # Claim available ceps for queued tasks and reconcile crashed runs
saisonnier enqueue -P devbox "Fix bug"        # Target another local or remote parcelle via -P / --parcelle (-P <host> picks the current repo on <host>)
```

### `vignoble` — Parcelle Registry, Inventory, Web UI & Suite Management

```bash
vignoble                                            # List ceps and worker status across current, local, and remote parcelles (version/drift shown once per host, fallback repo keys marked '(derived from directory name)')
vignoble -s -w                                      # Live-watch a compact per-parcelle summary in-place (--short / -s, --watch / -w, --watch-interval <secs>)
vignoble --attention                                # Show only parcelles and items needing user input or action (-u / --unread for unread finished runs)
vignoble --status blocked,waiting,needs-fix -f feature:auth # Filter active runs, queued tasks, and recent runs across parcelles by status and label (-n / --limit <N>, -a / --all)
vignoble list --by host                             # Group parcelles by host key (shows merged SSH host strings and host version/drift once per host; surfaces host_alias collisions)
vignoble list --by repo                             # Group parcelles by repository key ('<host>/<owner>/<name>' or directory-name fallback)
vignoble list --host devbox                         # Static filter by host key before SSH collection (never contacts filtered-out hosts)
vignoble list --repo github.com/owner/web-ui        # Static filter by repository key or remote URL before SSH collection
vignoble list web-ui --json                         # Filter inventory to a single parcelle (by full name, short name, or host key for the current repo) as JSON (includes host_key, repo_key, repo_key_is_dirname_fallback)
vignoble visit web-ui:syrah                         # Switch into a local cep (cd) or remote cep (ssh -t + tmux)
vignoble visit --claim --create devbox              # Claim a free cep (creating one if needed) on <host> for the current repo and switch into it
vignoble plant .                                    # Register the current Git repository (and its normalized 'origin' repo key) in ~/.config/vignoble/parcelles.toml
vignoble plant ~/personal/web-ui                    # Register another local repo (disambiguates duplicate basenames as '<parent>/<repo>')
vignoble plant user@devbox:~/projects/web-ui        # Register a remote SSH repository as '<short-host>/<repo>' (e.g. 'devbox/web-ui')
vignoble plant --use-main user@devbox:repos/ui      # Register a remote repo and enable main worktree pool fallback (cep.use-main-worktree=true)
vignoble plant --sync-config user@devbox:repos/ui   # Register a remote repo and push local ~/.config/vignoble/repos/<repo>.toml
vignoble plant --name work/ui .                     # Register with an explicit parcelle name
vignoble plant --refresh --all                      # Backfill missing 'repo' keys from 'origin' across all registered parcelles (--force to overwrite)
vignoble plant --refresh --force devbox/web-ui      # Re-read 'origin' and overwrite the recorded 'repo' key for one parcelle
vignoble uproot [web-ui]                            # Remove a registered parcelle from parcelles.toml (defaults to '.', accepts name, path, or host:path; alias: rm)
vignoble ui                                         # Start the multi-parcelle web UI (grouped by repository or host, with a per-host status and update panel) and open the browser
vignoble update                                     # Self-update vignoble, refresh suite links, backfill missing parcelle repo keys, and upgrade plugins
vignoble update --host devbox                       # Update vignoble on one remote machine by host key (short SSH label or host_alias)
vignoble update -P devbox/web-ui                    # Update vignoble on a target remote parcelle over SSH (supports short names)
vignoble update --all                               # Update vignoble across all remote machines in parallel once per host key (parcelles sharing a host_alias or short label collapse into one target; see 'vignoble list --by host')
vignoble postinstall                                # Ensure suite links exist and backfill missing parcelle repo keys (run once if your machine is already current)
vignoble plugin install [agents]                    # Install skill & hooks for Pi, Claude Code, Codex, OpenCode, or Mistral Vibe
vignoble plugin uninstall [agents]                  # Remove skill & hooks (interactive menu when omitted)
vignoble plugin upgrade                             # Upgrade already-installed agent plugins to match current version
vignoble plugin status                              # Check installed agent plugin status
```

## Configuration & Development

- **Common workflows & patterns:** [`docs/common-patterns.md`](docs/common-patterns.md)
- **Configuration reference:** [`docs/config.md`](docs/config.md)
- **Development, `-dev` / `-debug` binaries & releases:** [`docs/development.md`](docs/development.md)

Configure all tools in `~/.config/vignoble/config.toml` (global) or `./.vignoble.toml` (per-repo/directory):

```toml
[cep]
location = "~/worktrees"
template = "{repo}/{name}" # placeholders: {repo}, {name}, {parent}

[sarment]
remote = "origin"
squash = false
stages = ["main", "master", "prod", "preprod", "staging"]

[sarment.stage.staging]
branch_script = '''
git show origin/preprod:.gitlab-ci.yml | awk -F': ' '/CURRENT_STAGING/ {print $2; exit}'
'''

[saisonnier]
default_profile = "pi" # pi, claude, codex, opencode, vibe, or a custom profile (prompted on first run if unset)
default_model = "sonnet"
branch_template = "saisonnier/{run_id}"
base = "origin/main"

[saisonnier.hooks]
on_completed = 'saisonnier unhold --no-tick -f "depends-on:$SAISONNIER_RUN_ID" || true'
post_run = "echo Finished {run_id} on {branch} (base {base}, status {status})"

[saisonnier.profiles.pi.env]
# Merges with built-in defaults (such as PI_CLIPBOARD_OSC52 = "1")
PI_AUTOMODE_SETTINGS_JSON = '{"enabled":true,"worktree":"{path}","branch":"{branch}","base":"{base}"}'
```
