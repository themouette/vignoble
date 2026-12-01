# parcelle

Manage local and remote repositories across your `vignoble` workspace.

## Install

```bash
curl -fsSL https://raw.githubusercontent.com/themouette/vignoble/main/install.sh | bash
```

This installs `vignoble`, `sarment`, `cep`, `saisonnier`, and `parcelle` to `~/.local/bin`.

Enable `parcelle visit` and `parcelle claim` shell navigation and tab completions (`~/.zshrc` or `~/.bashrc`):

```bash
eval "$(vignoble shell-init --with-completion)"
```

## Usage

```bash
# List ceps and worker status across the implicit current repo and all registered parcelles
parcelle
parcelle list --json

# Filter inventory to a single parcelle (supports 4-step short-name resolution)
parcelle list web-ui
parcelle ls devbox --json

# Visit a local or remote parcelle or cep (`cd` locally or interactive `ssh -t` + `tmux` remotely)
parcelle visit web-ui:syrah
parcelle visit devbox/web-ui:syrah

# Claim an available cep on a local or remote parcelle and switch into it
parcelle claim --create -b feat/login -m "working on login" web-ui
parcelle claim --create devbox/web-ui

# Detach HEAD or release a cep back to the pool on a local or remote parcelle
parcelle detach web-ui:syrah
parcelle release --no-tick devbox/web-ui:syrah

# Register the current Git repository in ~/.config/vignoble/parcelles.toml
# (resolves the canonical main repository root even when invoked inside a linked cep worktree)
parcelle plant .

# Register another local repository (automatically disambiguates duplicate basenames as '<parent>/<repo>')
parcelle plant ~/personal/web-ui

# Register a local repository with an explicit name
parcelle plant --name work/web-ui ~/work/web-ui

# Register a remote SSH repository (expands '~' on the remote host, resolves the main repo root,
# and checks remote 'vignoble' / 'tmux' availability with optional install.sh bootstrap)
parcelle plant user@devbox.example.com:~/projects/web-ui

# Register a remote SSH repository and push local ~/.config/vignoble/repos/<repo>.toml
# (shows a unified diff and prompts before overwriting if the remote file differs; pass -y/--yes to auto-confirm)
parcelle plant --sync-config user@devbox:projects/web-ui

# Remove a registered parcelle from ~/.config/vignoble/parcelles.toml (supports short-name resolution)
parcelle uproot web-ui
parcelle rm personal/web-ui

# Update vignoble on one remote parcelle or across all unique remote parcelle hosts in parallel over SSH
vignoble update --parcelle devbox/web-ui
vignoble update --all
```

### Parcelle Name Resolution Precedence

When resolving `<parcelle>` in `parcelle list`, `parcelle uproot`, `saisonnier -P <parcelle>`, or `vignoble update -P <parcelle>`:

1. **Exact full-name match** (e.g. `web-ui` or `devbox/web-ui`)
2. **Unambiguous `<repo>` suffix match** (`<host>/<query>`)
3. **Unambiguous `<host>` prefix match** (`<query>/<repo>`)

## Configuration

Dynamic registrations written by `parcelle plant` are stored in `~/.config/vignoble/parcelles.toml` using quoted table keys (`[parcelle."<name>"]`) and merged on top of static `[parcelle.<name>]` entries from `~/.config/vignoble/config.toml`.
