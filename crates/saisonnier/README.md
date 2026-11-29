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

# Enqueue a task and immediately drain onto a free cep
saisonnier enqueue "Add unit tests for token refresh"

# Enqueue with explicit branch, agent profile, model, labels, or prompt file
saisonnier run -b feat/token-tests --profile claude -m opus -l feature:auth -l env=staging -f task.md

# Enqueue a task on hold (skipped by tick until unheld)
saisonnier enqueue --hold -b feat/staged-work "Prepare migration plan"

# Put queued tasks on hold or release hold by task ID, branch, or label filter
saisonnier hold <task-id-or-branch>
saisonnier hold -l feature:auth
saisonnier unhold <task-id-or-branch>
saisonnier unhold -l feature:auth

# Edit a queued task in $EDITOR or via flags
saisonnier edit <task-id>
saisonnier edit <task-id> -b feat/new-branch -m sonnet -l +priority:high -l -env:staging --hold
saisonnier edit <task-id> --unhold

# Add, update, or remove key:value labels on a queued task or run receipt
saisonnier label <task-or-run-id> +feature:ui -old

# Filter queued tasks, active workers, and recent runs by label or hold state
saisonnier list -l feature:auth -l -env:prod
saisonnier list --held
saisonnier list --ready

# View or follow (-f) run logs (rendered as Markdown; pass --raw for plain text)
saisonnier logs -f <run-id>
saisonnier logs --raw -n 100 <run-id>

# Inspect a queued task or run receipt, prompt, and trailing log output
saisonnier inspect <task-or-run-id>

# Claim an available cep and resume a saved agent session interactively
saisonnier resume <run-id>
saisonnier resume -m opus --tmux <run-id>

# Cancel a queued task or stop a running worker
saisonnier cancel <task-or-run-id>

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
resume = 'pi ${SAISONNIER_MODEL:+--model "$SAISONNIER_MODEL"} --session "$SAISONNIER_SESSION_PATH"'

[saisonnier.profiles.pi.env]
PI_AUTOMODE_SETTINGS_JSON = '{"enabled":true,"worktree":"{path}","branch":"{branch}"}'

[saisonnier.profiles.claude]
run = 'claude -p ${SAISONNIER_MODEL:+--model "$SAISONNIER_MODEL"} --session-id "$SAISONNIER_SESSION_ID" "$SAISONNIER_PROMPT"'
resume = 'claude ${SAISONNIER_MODEL:+--model "$SAISONNIER_MODEL"} --resume "$SAISONNIER_SESSION_ID"'

[parcelle.devbox]
host = "user@devbox"
path = "projects/my-repo"
```

`[saisonnier.profiles.<name>.env]` entries merge key-by-key across cascading configuration files without clearing the profile's built-in `run`, `resume`, or `model` settings. Environment values support `{run_id}`, `{prompt_file}`, `{branch}`, `{cep}`, `{path}`, `{session_path}`, `{session_id}`, and `{model}` placeholders, so you can scope settings like `PI_AUTOMODE_SETTINGS_JSON` strictly to `saisonnier` workers without redefining `profiles.pi.run`.

