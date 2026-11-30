# cep

Manage a pool of long-living, reusable Git worktrees named after French grape varieties (*cépages*).

## Install

```bash
curl -fsSL https://raw.githubusercontent.com/themouette/vignoble/main/install.sh | bash
```

This installs `vignoble`, `sarment`, `cep`, `saisonnier`, and `parcelle` to `~/.local/bin`.

For directory navigation (`cep cd`) and tab completions, add shell integration to your `~/.zshrc` or `~/.bashrc`:

```bash
eval "$(vignoble shell-init --with-completion)"
```

## Usage

```bash
# List all worktrees (main, detached pool worktrees, and claimed worktrees)
cep

# Create a new detached worktree in the pool with a random French grape variety name
cep create

# Create a named worktree and check out a branch
cep create syrah -b feat/login

# Claim an available worktree from the pool (or --create one if none is free)
cep claim -b feat/payment -m "working on payment"
cep claim --create --print-path

# Detach HEAD in a worktree while preserving its claim lock
cep detach syrah

# Release a worktree back to the pool (detaches HEAD, unlocks, and triggers `saisonnier tick`)
cep release syrah
cep release --no-tick syrah

# Navigate between worktrees (by name, branch, path, or '-' for previous)
cep cd syrah
cep cd feat/payment
cep cd -
cep cd

# Remove one or more worktrees from the pool
cep remove syrah
cep rm syrah merlot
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
