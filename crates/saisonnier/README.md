# saisonnier

Run autonomous coding-agent tasks across a pool of reusable `cep` worktrees.

## Install

```bash
curl -fsSL https://raw.githubusercontent.com/themouette/vignoble/main/install.sh | bash
```

This installs `vignoble`, `sarment`, `cep`, and `saisonnier` to `~/.local/bin`.

## Usage

```bash
# Show queued tasks, active workers, and recent runs (marks unread runs with ✨ and zero-commit runs with 💬)
saisonnier

# Start an interactive session in tmux and attach immediately (prompt is optional)
saisonnier run "Add unit tests for token refresh"

# Start or queue an interactive session in the background (-d / --detach, or --hold to stage on hold)
saisonnier run -d -b feat/token-tests --profile claude -m opus -l feature:auth -f task.md

# Enqueue a one-shot autonomous task (`enqueue` or `run --print`)
saisonnier enqueue "Add unit tests for token refresh"

# Enqueue with explicit branch, agent profile, model, labels, or prompt file
saisonnier enqueue -b feat/token-tests --profile claude -m opus -l feature:auth -l env=staging -f task.md

# Enqueue a task on hold (skipped by tick until unheld)
saisonnier enqueue --hold -b feat/staged-work "Prepare migration plan"

# Put queued tasks on hold or release hold by task ID, branch, or label filter
saisonnier hold <task-id-or-branch>
saisonnier hold -l feature:auth
saisonnier unhold <task-id-or-branch>
saisonnier unhold -l feature:auth

# Send a follow-up prompt to a running session and wait for its turn to finish
saisonnier send <cep|branch|run-id> "Also test expired refresh tokens" --wait

# Wait for a target (or any active run) to enter blocked (❓), waiting (💬), or finished
saisonnier wait [<cep|branch|run-id>] [--until blocked|waiting|finished] [--timeout <secs>]

# Edit a queued task in $EDITOR or via flags
saisonnier edit <task-id>
saisonnier edit <task-id> -b feat/new-branch -m sonnet -l +priority:high -l -env:staging --hold
saisonnier edit <task-id> --unhold

# Add, update, or remove key:value labels on a queued task or run receipt
saisonnier label <cep|branch|task-or-run-id> +feature:ui -old

# Filter queued tasks, active workers, and recent runs by label or hold state
saisonnier list -l feature:auth -l -env:prod
saisonnier list --held
saisonnier list --ready

# View or follow (-f) run logs (rendered as Markdown; pass --raw for plain text)
saisonnier logs -f <cep|branch|run-id>
saisonnier logs --raw -n 100 <cep|branch|run-id>

# Inspect a queued task or run receipt, prompt, and trailing log output
saisonnier inspect <cep|branch|task-or-run-id>

# Resume a past run in its original cep or attach to an active run (auto-selects when omitted; detach with Ctrl-\, /detach, or saisonnier detach)
saisonnier resume [<cep|branch|run-id>]
saisonnier attach [<cep|branch|run-id>]
saisonnier resume --recreate-branch <run-id>
saisonnier resume --detach <run-id>
saisonnier resume -b feat/reopened <run-id>
saisonnier detach

# Cancel a queued task or stop a running worker
saisonnier cancel <cep|branch|task-or-run-id>

# Remove finished run receipts and release held ceps
saisonnier clean
saisonnier clean --all

# Claim free ceps for queued tasks and reconcile crashed sessions
saisonnier tick
```

## Configuration

`saisonnier` shares the unified `vignoble` TOML configuration files (`~/.config/vignoble/config.toml`, `~/.config/vignoble/repos/<repo>.toml`, or `.vignoble.toml`):

```toml
[saisonnier]
default_profile = "pi"
default_model = "sonnet"
branch_template = "saisonnier/{run_id}"
base = "origin/main"

[saisonnier.profiles.pi]
model = "opus"
run = 'pi -p ${SAISONNIER_MODEL:+--model "$SAISONNIER_MODEL"} --session "$SAISONNIER_SESSION_PATH" "$SAISONNIER_PROMPT"'
interactive = 'pi ${SAISONNIER_MODEL:+--model "$SAISONNIER_MODEL"} --session "$SAISONNIER_SESSION_PATH" ${SAISONNIER_PROMPT:+"$SAISONNIER_PROMPT"}'
resume = 'pi ${SAISONNIER_MODEL:+--model "$SAISONNIER_MODEL"} --session "$SAISONNIER_SESSION_PATH"'

[saisonnier.profiles.pi.env]
PI_AUTOMODE_SETTINGS_JSON = '{"enabled":true,"worktree":"{path}","branch":"{branch}"}'

[saisonnier.profiles.claude]
run = 'claude -p ${SAISONNIER_MODEL:+--model "$SAISONNIER_MODEL"} --session-id "$SAISONNIER_SESSION_ID" "$SAISONNIER_PROMPT"'
interactive = 'claude ${SAISONNIER_MODEL:+--model "$SAISONNIER_MODEL"} --session-id "$SAISONNIER_SESSION_ID" ${SAISONNIER_PROMPT:+"$SAISONNIER_PROMPT"}'
resume = 'claude ${SAISONNIER_MODEL:+--model "$SAISONNIER_MODEL"} --resume "$SAISONNIER_SESSION_ID"'

[parcelle.devbox]
host = "user@devbox"
path = "projects/my-repo"
```

`[saisonnier.profiles.<name>.env]` entries merge key-by-key across cascading configuration files without clearing the profile's built-in `run`, `resume`, or `model` settings. Environment values support `{run_id}`, `{prompt_file}`, `{branch}`, `{cep}`, `{path}`, `{session_path}`, `{session_id}`, and `{model}` placeholders, so you can scope settings like `PI_AUTOMODE_SETTINGS_JSON` strictly to `saisonnier` workers without redefining `profiles.pi.run`.

