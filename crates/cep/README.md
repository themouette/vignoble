# cep

Manage a pool of long-living, reusable Git worktrees named after French grape varieties (*cépages*).

## Install

```bash
curl -fsSL https://raw.githubusercontent.com/themouette/vignoble/main/install.sh | bash
```

This installs `vignoble`, `sarment`, `cep`, and `saisonnier` to `~/.local/bin`.

For directory navigation (`cep cd` / `cep claim` and `vignoble visit`) and tab completions, add shell integration to your `~/.zshrc` or `~/.bashrc`:

```bash
eval "$(vignoble shell-init --with-completion)"
```

## Usage

```bash
# List all worktrees (main, detached pool worktrees, and claimed worktrees)
cep
cep list -P web-ui
cep list -P devbox

# Create a new detached worktree in the pool with a random French grape variety name
cep create

# Create a named worktree and check out a branch
cep create syrah -b feat/login

# Claim an available worktree from the pool (or --create one if none is free)
cep claim -b feat/payment -m "working on payment"
cep claim main -b feat/payment -m "working in main checkout"
cep claim --create --print-path
cep claim --create -b feat/payment -P devbox
cep claim --create -b feat/payment -P devbox/web-ui

# Detach HEAD in a worktree while preserving its claim lock
cep detach syrah
cep detach web-ui:syrah

# Release a worktree back to the pool (detaches HEAD, unlocks, and triggers `saisonnier tick`)
cep release syrah
cep release --no-tick syrah
cep release --no-tick devbox/web-ui:syrah

# View, enable, or disable claiming the main worktree when no pooled cep is free (cep.use-main-worktree)
cep main
cep main --enable
cep main -P devbox/web-ui --enable
cep main --disable

# Navigate between worktrees or parcelles (by name, branch, path, '-' for previous, or '<parcelle>[:<cep>]')
cep cd syrah
cep cd feat/payment
cep cd web-ui:syrah
cep cd -
cep cd

# Remove one or more worktrees from the pool
cep remove syrah
cep rm syrah merlot
cep rm web-ui:syrah web-ui:merlot
```

### Status Symbols

- `*` : upstream only
- `✔` : up to date with upstream
- `⬆` : ahead of upstream (needs push)
- `⬇` : behind upstream (needs pull)
- `⤮` : diverged from upstream
- `?` : local only (no upstream)

### Agent Harness Icons

Installed automatically via `vignoble plugin install`:

- `🤖` : coding agent is actively working in the worktree
- `❓` : coding agent is blocked on a question or permission prompt
- `💬` : coding agent is idle or waiting for user input

## Configuration

`cep` shares the unified `vignoble` TOML configuration files, loaded and merged from lowest to highest precedence:

1. `~/.config/vignoble/config.toml`, `~/.config/vignoble.toml`, or `~/.config/vignoble`
2. `~/.vignoble` or `~/.vignoble.toml`
3. Any parent `.vignoble` or `.vignoble.toml` file walking down to the current directory
4. `<repo-root>/.vignoble` or `<repo-root>/.vignoble.toml`
5. `./.vignoble` or `./.vignoble.toml`

```toml
[cep]
# Optional base directory for new worktrees (defaults to parent of main repository).
# Supports `~` expansion.
location = "~/worktrees"

# Relative path template under `location` (or absolute path template).
# Placeholders: {repo}, {name}, {parent}
template = "{repo}-worktrees/{name}"

# Optional default base ref when creating a detached worktree
# base_ref = "origin/main"
```
