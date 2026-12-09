# `vignoble` Configuration Reference

All tools in the **`vignoble`** suite (**`cep`**, **`sarment`**, and **`saisonnier`**) share a unified, cascading TOML configuration system. For end-to-end recipes combining these settings (such as stacked task chains with `on_completed` and branch hygiene in `pre_run`), see [**`docs/common-patterns.md`**](common-patterns.md).

---

## 1. File Discovery & Cascading Precedence

Configuration files are discovered and merged from **lowest to highest precedence**:

1. **Built-in defaults**
2. **Global XDG / OS config directory:**
   - `~/.config/vignoble/config.toml` (and OS config dir, e.g. `~/Library/Application Support/vignoble/config.toml` on macOS)
   - `~/.config/vignoble.toml`
   - `~/.config/vignoble` (when it is a file)
3. **Home directory:**
   - `~/.vignoble`
   - `~/.vignoble.toml`
4. **Centralized per-repository drop-in files (`<repo>` = main repository directory name, e.g. `web-ui`):**
   - `~/.config/vignoble/repos/<repo>.toml` (and OS config dir `vignoble/repos/<repo>.toml`)
   - `~/.config/vignoble/repos/<repo>` (when it is a file)
5. **Parent directories (walking down from `/` to the parent of the current working directory):**
   - `<parent>/.vignoble`
   - `<parent>/.vignoble.toml`
6. **Main Git repository root (even when running inside a secondary `cep` worktree):**
   - `<main-repo-root>/.vignoble`
   - `<main-repo-root>/.vignoble.toml`
7. **Current working directory:**
   - `./.vignoble`
   - `./.vignoble.toml`
8. **CLI flags** (highest precedence)

> **Note on `[repos."<repo>"]` sections:** Any configuration file (most commonly `~/.config/vignoble/config.toml`) can also include `[repos."<repo>"]` sections. Those inline repo sections are applied immediately after the file's own `[cep]`, `[sarment]`, and `[saisonnier]` sections.
>
> **Tip:** Run `cep --help`, `sarment --help`, or `saisonnier --help` in any directory to see the exact list of active configuration files currently in use.

---

## 2. `cep` — Worktree Pool Configuration (`[cep]`)

Configure `cep` under the `[cep]` table (or at the top level of a `.vignoble` / `.vignoble.toml` file):

```toml
[cep]
location = "~/worktrees"
template = "{repo}-worktrees/{name}"
base_ref = "origin/main"
```

### Entries

| Key | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `location` | `string` (optional) | `{parent}` (parent directory of the main repository) | Base directory under which relative `template` paths are resolved. Supports `~` home expansion and `{repo}`, `{name}`, `{parent}` placeholders. |
| `template` | `string` | `"{repo}-worktrees/{name}"` | Path template for each worktree. If `template` expands to an absolute path (or starts with `~/...`), it is used directly; otherwise it is joined onto `location`. |
| `base_ref` | `string` (optional) | Inferred (`origin/HEAD` → `origin/{main,master,prod}` → `{main,master,prod}` → `HEAD`) | Default Git ref used when creating a detached worktree (`cep create`) or starting a new branch on claim (`cep claim -b <new-branch>`). Overridden by `--base`. |

### Per-Clone Git Configuration (`<git-common-dir>/config`)

| Git Config Key | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `cep.use-main-worktree` | `bool` | `false` (unset) | Allow `cep claim` (when no `<cep>` target is given) and `saisonnier tick` / `saisonnier run` to claim the main repository checkout (via `<git-common-dir>/vignoble/main.locked`) after all free linked `cep` worktrees are in use, provided the main checkout is unlocked, has no uncommitted changes, and has no active agent marker (`cep.state.<name>.marker`, whose owner PID is tracked in `cep.state.<name>.pid` and auto-cleared when the process exits). Managed via `cep main [--enable \| --disable] [-P <parcelle>]`, `vignoble plant [--use-main \| --no-use-main]`, or the `vignoble ui` Worktree Pool drawer toggle. |
| `cep.state.<name>.marker` / `cep.state.<name>.pid` | `string` / `int` | Unset | Runtime agent activity badge (`🤖`, `💬`, `❓`, or sticky `⚠️`) and owning agent process ID recorded by `vignoble agent-state set`. When `cep.state.<name>.pid` is set and the process is no longer alive, `get_agent_marker` and `list_agent_markers` automatically clear both keys. |

### Template Placeholders

Both `location` and `template` support:
- **`{repo}`**: Directory name of the main Git repository (e.g. `web-ui`).
- **`{name}`**: Short name of the worktree (e.g. `syrah`, `merlot`).
- **`{parent}`**: Absolute path to the parent directory of the main Git repository.
- **`~` / `~/`**: Expanded to the current user's `$HOME` directory.

### Examples

**Default layout (sibling `<repo>-worktrees/<name>` directory):**
```toml
# For a repo at ~/projects/my-app, worktree "syrah" is created at:
# ~/projects/my-app-worktrees/syrah
[cep]
template = "{repo}-worktrees/{name}"
```

**Centralized worktree directory in `~/worktrees/<repo>/<name>`:**
```toml
[cep]
location = "~/worktrees"
template = "{repo}/{name}"
```

---

## 3. `sarment` — Branch Stages & Cleanup Configuration (`[sarment]`)

Configure `sarment` under the `[sarment]` table (or at the top level of a `.vignoble` / `.vignoble.toml` file):

```toml
[sarment]
remote = "origin"
squash = false
stages = ["main", "master", "prod", "preprod", "staging"]
```

### Top-Level `[sarment]` Entries

| Key | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `remote` | `string` | `"origin"` | Git remote used for `git fetch`, upstream tracking fallback (`<remote>/<branch>`), and stage branch comparisons. Overridden by `--remote`. |
| `squash` | `bool` | `false` | Enable squash-merge commit detection by default across stages. Overridden by `--squash`. |
| `stages` | `array of strings` | `["main", "master", "prod", "preprod", "staging"]` | Ordered waterfall list of stages from **highest to lowest**. Defining `stages` in a higher-precedence file replaces the list; omitting `stages` inherits the list from lower-precedence files. |

> **Implicit `dev` stage:** Any branch that is not matched by any stage in `stages` automatically falls into `dev` (`Unmerged`).
>
> **`prod` stage alias:** Running `sarment list prod` or `sarment clean prod` in a repository whose production branch is `main` or `master` (and where no `prod` branch exists) automatically aliases `prod` to `main` or `master`.

---

### Per-Stage Configuration (`[sarment.stage.<name>]` or `[stage.<name>]`)

Each stage listed in `stages` can optionally have a `[sarment.stage.<name>]` table to customize how branches are matched and displayed.

If a stage in `stages` has **no** `[sarment.stage.<name>]` table, it defaults to static branch mode (`branch = "<name>"`).

| Key | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `branch` | `string` | `"<stage-name>"` | **Mode 1 (Static branch):** Target branch name (checked via `git branch --merged <remote>/<branch>`). If the branch does not exist in the repository, the stage is silently hidden. |
| `branch_script` *(alias `script`)* | `string` | — | **Mode 2 (Dynamic branch script):** Shell script executed **once per run** (`sh -c`). Its first non-empty `stdout` line is used as the target branch name. `$GIT_REMOTE` is passed in the environment. |
| `check_script` | `string` | — | **Mode 3 (Per-branch check script):** Shell script executed **in parallel for each remaining candidate branch** (`$1` and `$BRANCH_NAME` = branch name, `$GIT_REMOTE` = remote). Exit code `0` assigns the branch to this stage; the first non-empty line of `stdout` is displayed as an inline annotation next to the branch. |
| `label` | `string` | Built-in per stage name | Display header for the stage in `sarment` output. |
| `color` | `string` | Built-in per stage name | Header color: `"green"`, `"magenta"` / `"purple"`, `"orange"` / `"yellow"`, `"blue"`, `"cyan"`, `"red"`, `"grey"` / `"gray"`, or `"bold"`. |

#### Built-in Stage Labels & Colors

| Stage Name | Default `label` | Default `color` |
| :--- | :--- | :--- |
| `main`, `master`, `prod` | `"In production"` | `"green"` |
| `preprod` | `"In pre-production"` | `"magenta"` |
| `staging` | `"In staging"` | `"orange"` |
| `partial-staging` | `"In partial staging"` | `"yellow"` |
| `dev` *(implicit fallback)* | `"Unmerged"` | `"blue"` |
| Any custom `<name>` | `"In <name>"` | `"cyan"` |

#### Cascading Stage Merge Rules

- When multiple config files configure the same `[sarment.stage.<name>]`, `label` and `color` are inherited unless overridden.
- Resolution modes (`branch`, `branch_script`, `check_script`) are mutually exclusive: if a higher-precedence config sets `check_script`, it replaces a lower-precedence `branch` or `branch_script` on that stage.

### Stage Examples

**1. Dynamic `staging` branch resolved from `.gitlab-ci.yml` (`branch_script`):**
```toml
[sarment.stage.staging]
label = "In staging"
color = "orange"
branch_script = '''
for ref in origin/preprod origin/prod origin/master origin/main; do
  if git show "$ref:.gitlab-ci.yml" >/dev/null 2>&1; then
    git show "$ref:.gitlab-ci.yml" | awk -F': ' '/CURRENT_STAGING/ {print $2; exit}'
    exit 0
  fi
done
'''
```

**2. Full vs. partial multi-service staging (`check_script` with inline annotations):**
```toml
[sarment]
stages = ["main", "prod", "preprod", "staging", "partial-staging"]

[sarment.stage.staging]
label = "In staging"
color = "orange"
check_script = '''
branch="$1"
# Exit 0 when $branch is integrated into all target staging branches
'''

[sarment.stage.partial-staging]
label = "In partial staging"
color = "yellow"
check_script = '''
branch="$1"
# Exit 0 when $branch is integrated into at least one target staging branch.
# First line of stdout is shown next to the branch in `sarment`:
echo "1/2 staging branches"
exit 0
'''
```

---

## 4. Centralized Per-Repository Configuration (No Files in Repo Root)

When working in shared repositories where you cannot commit a `.vignoble.toml` file (and want all your configuration centralized in `~/.config/vignoble/`), `vignoble` resolves the **main repository directory name** (`<repo>`, e.g. `web-ui` or `dd-source`) via `git rev-parse --git-common-dir`—so it matches `"web-ui"` even when your shell is inside a linked `cep` worktree like `~/worktrees/web-ui/syrah`. When a repository is registered as a parcelle (such as `"work/web-ui"` in `~/.config/vignoble/parcelles.toml`), `[repos."<parcelle-name>"]` and `~/.config/vignoble/repos/<parcelle-name>.toml` take precedence over `[repos."<repo-basename>"]` and `~/.config/vignoble/repos/<repo-basename>.toml`.

You can organize per-repository configuration in two ways (or combine them):

### Option A: Inline `[repos."<repo>"]` sections in `~/.config/vignoble/config.toml`

Best for keeping everything in a single dotfiles-tracked file with concise per-repository overrides:

```toml
# Global defaults for all repositories
[cep]
location = "~/worktrees"
template = "{repo}/{name}"

[sarment]
remote = "origin"
stages = ["main", "master", "prod", "preprod", "staging"]

# Per-repository override for `web-ui`
[repos."web-ui".sarment]
stages = ["prod", "preprod", "staging"]

[repos."web-ui".sarment.stage.staging]
branch_script = '''
git show origin/preprod:.gitlab-ci.yml | awk -F': ' '/CURRENT_STAGING/ {print $2; exit}'
'''

# Per-repository override for `dd-source` (both sarment and cep)
[repos."dd-source".cep]
location = "/Volumes/fast-ssd/worktrees"

[repos."dd-source".sarment]
stages = ["main", "staging", "partial-staging"]
```

### Option B: Drop-in files in `~/.config/vignoble/repos/<repo>.toml`

Best when a repository has longer scripts (`branch_script` / `check_script`) that you want to isolate in a dedicated file:

```text
~/.config/vignoble/
├── config.toml              # Global defaults
└── repos/
    ├── web-ui.toml          # Automatically loaded when main repo is "web-ui"
    └── dd-source.toml       # Automatically loaded when main repo is "dd-source"
```

Inside `~/.config/vignoble/repos/web-ui.toml`, use the standard top-level `[sarment]` / `[cep]` / `[saisonnier]` schema (no `[repos."web-ui"]` prefix required):

```toml
[sarment]
stages = ["prod", "preprod", "staging"]

[sarment.stage.staging]
branch_script = '''
git show origin/preprod:.gitlab-ci.yml | awk -F': ' '/CURRENT_STAGING/ {print $2; exit}'
'''
```

---

## 5. `saisonnier` — Autonomous Worker Configuration (`[saisonnier]` & `[parcelle]`)

`saisonnier` and `vignoble plugin` ship with 5 declarative built-in agent profiles out of the box (defined in `crates/saisonnier/src/defaults.toml`):
- **Pi (`pi`)** — `display_name = "Pi"` (`${PI_CODING_AGENT_DIR:-~/.pi/agent}`)
- **Claude Code (`claude`)** — `display_name = "Claude Code"` (`~/.local/share/vignoble/claude-plugin` & `${CLAUDE_CONFIG_DIR:-~/.claude}/settings.json`)
- **Codex (`codex`)** — `display_name = "Codex"` (`${CODEX_HOME:-~/.codex}`)
- **OpenCode (`opencode`)** — `display_name = "OpenCode"` (`~/.config/opencode`)
- **Mistral Vibe (`vibe`)** — `display_name = "Mistral Vibe"` (`${VIBE_HOME:-~/.vibe}`)

### First-Run Default Profile Selection

`default_profile` starts unset (`None`) until configured. When you run `saisonnier run`, `saisonnier enqueue` (without `--profile`), or `vignoble plugin install` interactively while `default_profile` is unset, `vignoble` prompts you to choose your default coding agent (pre-selecting installed plugins or binaries found in `$PATH`) and writes `default_profile = "<slug>"` under `[saisonnier]` in `~/.config/vignoble/config.toml` while preserving existing comments and sections. In non-interactive environments, pass `--profile <agent>` or configure `default_profile` in `~/.config/vignoble/config.toml` or `.vignoble.toml`.

Configure `saisonnier` under `[saisonnier]` (and optional remote hosts under `[parcelle.<name>]`):

```toml
[saisonnier]
default_profile = "pi"
default_model = "sonnet"
branch_template = "saisonnier/{run_id}"
base = "origin/main"

[saisonnier.hooks]
pre_run = "echo Starting {run_id} on {cep}"
on_completed = 'saisonnier unhold --no-tick -f "depends-on:$SAISONNIER_RUN_ID" || true'
on_failed = ["notify-send", "Saisonnier failed", "{run_id} ({status})"]
post_run = "echo Finished {run_id} with status {status}"

[saisonnier.profiles.pi]
model = "opus"

[saisonnier.profiles.pi.env]
PI_AUTOMODE_SETTINGS_JSON = '{"enabled":true}'

# Define or customize any agent profile declaratively in TOML:
[saisonnier.profiles.custom-agent]
display_name = "Custom Agent"
run = 'custom-agent --headless ${SAISONNIER_MODEL:+--model "$SAISONNIER_MODEL"} "$SAISONNIER_PROMPT" > "$SAISONNIER_SESSION_PATH"'
interactive = 'custom-agent ${SAISONNIER_MODEL:+--model "$SAISONNIER_MODEL"} ${SAISONNIER_PROMPT:+"$SAISONNIER_PROMPT"}'
resume = 'custom-agent --resume "$SAISONNIER_SESSION_ID" ${SAISONNIER_MODEL:+--model "$SAISONNIER_MODEL"}'
session_file = "{session_path}"

[parcelle.devbox]
host = "user@devbox"
path = "projects/my-repo"
repo = "github.com/owner/my-repo"
host_alias = "devbox"
```

### `[saisonnier]` Entries

| Key | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `default_profile` | `string` (optional) | Unset (prompted on first interactive run and saved to `~/.config/vignoble/config.toml`) | Default agent profile name used when `--profile` is omitted. |
| `default_model` *(alias `model`)* | `string` (optional) | — | Default model name or pattern when neither `--model` nor `profiles.<name>.model` is set. When omitted, the agent CLI uses its own default model. |
| `branch_template` | `string` | `"saisonnier/{run_id}"` | Branch name template used when `--branch` is omitted. Supports `{run_id}`, `{slug}`, and `{user}`. |
| `base` | `string` (optional) | Falls back to `[cep].base_ref` / inferred default | Default base ref when creating a branch for a task. |
| `hooks.pre_run` | `string` or `array of strings` (optional) | — | Lifecycle hook command executed in the worktree right before spawning the agent. If `pre_run` exits non-zero, the run fails cleanly (`status = "failed"`) without running the agent. |
| `hooks.on_completed` | `string` or `array of strings` (optional) | — | Lifecycle hook command executed after a `completed` run writes its receipt, **before** releasing its `cep` to the pool and **before** the post-run `saisonnier tick` drains the queue. Non-zero exit logs a warning without changing the receipt status. |
| `hooks.on_failed` | `string` or `array of strings` (optional) | — | Lifecycle hook command executed after a `dirty`, `failed`, or reconciled `crashed` run writes its receipt. Non-zero exit logs a warning without changing the receipt status. |
| `hooks.post_run` | `string` or `array of strings` (optional) | — | Lifecycle hook command executed after any terminal run status (`completed`, `no_changes`, `dirty`, `failed`, `crashed`), after `on_completed` or `on_failed` and before releasing the `cep` or running the post-run `saisonnier tick`. Non-zero exit logs a warning without changing the receipt status. |
| `profiles.<name>.display_name` | `string` (optional) | Built-in display name or `<name>` | Human-readable agent name displayed in `vignoble plugin` and interactive pickers. |
| `profiles.<name>.model` *(alias `default_model`)* | `string` (optional) | Falls back to `[saisonnier].default_model` | Default model for `<name>`, overridable per queued task (`saisonnier enqueue -m` / `saisonnier run -m` / `saisonnier edit -m`) or at launch/attach (`saisonnier tick -m` / `saisonnier resume -m`). |
| `profiles.<name>.run` | `string` or `array of strings` | Built-in defaults for `pi`, `claude`, `codex`, `opencode`, and `vibe` | Autonomous one-shot command template (`saisonnier enqueue` or `saisonnier run --print`). Supports `{run_id}`, `{task_id}`, `{status}`, `{prompt_file}`, `{log_path}`, `{branch}`, `{base}`, `{cep}`, `{path}`, `{start_sha}`, `{end_sha}`, `{exit_code}`, `{session_path}`, `{session_id}`, `{model}`, and `{labels}` placeholders, plus `$VIGNOBLE_SAISONNIER=1`, `$SAISONNIER_RUN_ID`, `$SAISONNIER_TASK_ID`, `$SAISONNIER_STATUS`, `$SAISONNIER_PROMPT`, `$SAISONNIER_PROMPT_FILE`, `$SAISONNIER_LOG_PATH`, `$SAISONNIER_SESSION_PATH`, `$SAISONNIER_SESSION_ID`, `$SAISONNIER_CONTINUE_FROM`, `$SAISONNIER_CEP`, `$SAISONNIER_WORKTREE_PATH`, `$SAISONNIER_BRANCH`, `$SAISONNIER_BASE`, `$SAISONNIER_START_SHA`, `$SAISONNIER_END_SHA`, `$SAISONNIER_EXIT_CODE`, `$SAISONNIER_MODEL`, and `$SAISONNIER_LABELS` environment variables. |
| `profiles.<name>.interactive` | `string` or `array of strings` | Built-in defaults for `pi`, `claude`, `codex`, `opencode`, and `vibe` | Interactive session command template used by `saisonnier run [prompt]` (falls back to `resume` or `run` when omitted). Runs on the dedicated `tmux -L vignoble` socket with `alternate-screen off`, `extended-keys on` (`csi-u`), `set-clipboard on`, `allow-passthrough on`, `terminal-features` (`*:clipboard`, `xterm-kitty:extkeys`, `screen*:extkeys`, `tmux*:extkeys`), and `Ctrl-\` detach so `saisonnier logs`, `saisonnier inspect`, `saisonnier send`, and `saisonnier wait` can interact with and capture unwrapped scrollback while forwarding modified keys (like `Shift+Enter`) and OSC 52 clipboard copies. |
| `profiles.<name>.resume` | `string` or `array of strings` | Built-in defaults for `pi`, `claude`, `codex`, `opencode`, and `vibe` | Interactive resume command template used by `saisonnier resume [-m <model>] [--inline] [<target>]` (alias `saisonnier attach`). Wrapped in the `saisonnier exec` lifecycle inside `tmux` by default (or directly in the current terminal when `--inline` is passed) so resumed runs update their receipt, auto-release clean ceps on exit, and drain the queue. |
| `profiles.<name>.session_file` | `string` (optional) | Built-in defaults for `pi`, `claude`, `codex`, `opencode`, and `vibe` | Session JSONL path or single-segment `*` glob pattern supporting `{session_path}`, `{session_id}`, `~`, and `${VAR:-default}` for live transcript formatting and agent-minted session ID discovery. |
| `profiles.<name>.env` | `table of string = string` | `{}` (`{ PI_CLIPBOARD_OSC52 = "1" }` for `pi`) | Per-profile environment variables passed to `run`, `interactive`, `resume`, and lifecycle hooks. Values support `{run_id}`, `{task_id}`, `{status}`, `{prompt_file}`, `{log_path}`, `{branch}`, `{base}`, `{cep}`, `{path}`, `{start_sha}`, `{end_sha}`, `{exit_code}`, `{session_path}`, `{session_id}`, `{model}`, and `{labels}` placeholders. Entries merge key-by-key across cascading config files without clearing `run`, `interactive`, `resume`, `model`, or built-in `env` defaults, and built-in `VIGNOBLE_SAISONNIER` / `SAISONNIER_*` variables remain authoritative. |
| `profiles.<name>.plugin` | `table` (global config only) | Built-in defaults for `pi`, `claude`, `codex`, `opencode`, and `vibe` | Declarative `vignoble plugin` specification (`install_dir`, `skill_path`, `cleanup_dirs`, `files`, `json_patches`, and `toml_patches`). Loaded exclusively from embedded `defaults.toml` and user-global `~/.config/vignoble/config.toml` (ignored in repo-local `.vignoble.toml`). |

#### Lifecycle Hooks (`[saisonnier.hooks]`)

`[saisonnier.hooks]` cascades across global, repository, parcelle, and local `.vignoble.toml` files (higher-precedence files override individual hook fields `pre_run`, `on_completed`, `on_failed`, and `post_run` when set). When `saisonnier` reconciles a crashed worker (`running -> crashed`) or an externally committed branch (`dirty -> completed`), it populates `end_sha` and fires the corresponding lifecycle hooks once before draining the queue. Hooks execute with `current_dir` set to the worktree path (or the main repository root if the worktree path no longer exists) and receive both `{...}` template placeholders and environment variables:

- `VIGNOBLE_SAISONNIER=1`
- `SAISONNIER_HOOK` (`pre_run`, `on_completed`, `on_failed`, `post_run`)
- `SAISONNIER_RUN_ID` (`{run_id}`)
- `SAISONNIER_TASK_ID` (`{task_id}`)
- `SAISONNIER_STATUS` (`{status}`: `running`, `completed`, `no_changes`, `dirty`, `failed`, `crashed`, `cancelled`)
- `SAISONNIER_CEP` (`{cep}`)
- `SAISONNIER_WORKTREE_PATH` (`{path}`)
- `SAISONNIER_BRANCH` (`{branch}`)
- `SAISONNIER_BASE` (`{base}`)
- `SAISONNIER_START_SHA` (`{start_sha}`)
- `SAISONNIER_END_SHA` (`{end_sha}`)
- `SAISONNIER_EXIT_CODE` (`{exit_code}`)
- `SAISONNIER_LABELS` (`{labels}`)
- `SAISONNIER_PROMPT_FILE` (`{prompt_file}`)
- `SAISONNIER_SESSION_PATH` (`{session_path}`)
- `SAISONNIER_SESSION_ID` (`{session_id}`)
- `SAISONNIER_LOG_PATH` (`{log_path}`)

> **Tip:** See [**Common Workflows & Patterns (`docs/common-patterns.md`)**](common-patterns.md) for practical `[saisonnier.hooks]` recipes, including advancing stacked task chains in `on_completed` and running `sarment clean prod -y` in `pre_run`.

#### Example: Scoping `PI_AUTOMODE_SETTINGS_JSON` to `saisonnier` Workers

Because `[saisonnier.profiles.<name>.env]` merges into built-in profiles without clearing `run` or `resume`, you can pass environment variables such as `PI_AUTOMODE_SETTINGS_JSON` only when `pi` is launched by `saisonnier`:

```toml
[saisonnier.profiles.pi.env]
PI_AUTOMODE_SETTINGS_JSON = '''
{
  "enabled": true,
  "worktree": "{path}",
  "branch": "{branch}"
}
'''
```

### Storage & Lifecycle Artifacts (`<git-common-dir>/vignoble/`)

- `main.locked` — Atomic lock file recording the claim reason when the main repository checkout is claimed via `saisonnier` (`cep.use-main-worktree = true`) or `cep claim` / `cep claim main` / `cep claim <main_short_name>`.
- `queue/<task-id>.json` — Queued tasks created by `saisonnier enqueue` or `saisonnier run`, editable via `saisonnier edit [<task-id>] [-f <filter>]`, holdable via `saisonnier hold` / `unhold`, or removable via `saisonnier cancel [<cep|branch|task-id>...] [-f <filter>]`.
- `runs/<run-id>.json` — Run receipt (`running`, `completed`, `no_changes`, `dirty`, `failed`, `crashed`, `cancelled`, `seen` unread/reviewed tracking, and per-turn `turns` entries recording `cep`, `host_key`, `repo_key`, and optional `parcelle` forwarded via `VIGNOBLE_PARCELLE` / `VIGNOBLE_HOST_KEY` on remote dispatches), inspected via `saisonnier inspect <cep|branch|run-id>` and removed via `saisonnier clean [<run-id>...] [-a] [--force] [-f <filter>]`.
- `runs/<run-id>.log` — Combined stdout/stderr or unwrapped `tmux capture-pane -p -J` pane output captured during execution, viewable or streamable via `saisonnier logs [-f] [-n <lines>] [--raw] <cep|branch|run-id>`.
- `runs/<run-id>.prompt.md` — Task prompt snapshot passed to the worker via `{prompt_file}` and `$SAISONNIER_PROMPT` / `$SAISONNIER_PROMPT_FILE`.
- `runs/<run-id>.session.jsonl` — Agent session path exposed via `{session_path}` / `$SAISONNIER_SESSION_PATH` for `saisonnier resume [<cep|branch|run-id>]`.

### `[parcelle.<name>]` Entries (`config.toml` & `parcelles.toml`)

Parcelles can be defined in `~/.config/vignoble/config.toml` or registered dynamically in `~/.config/vignoble/parcelles.toml` via `vignoble plant [--name <name>] [--sync-config] [-y|--yes] [<path|[user@]host:path>]` (`parcelles.toml` entries take precedence over static `config.toml` entries field-by-field, and an empty string `""` clears an inherited `host`, `repo`, or `host_alias`). When planting a local or remote SSH target, `vignoble plant` resolves the canonical main repository root, records the normalized `repo` key from the `origin` remote URL when absent (without overwriting an existing `repo` in `config.toml` or `parcelles.toml`), checks remote `vignoble` and `tmux` availability (offering `install.sh` + `vignoble plugin install all` bootstrap if `vignoble` is missing), and pushes `~/.config/vignoble/repos/<repo>.toml` when `--sync-config` is passed. Existing parcelles missing `repo` are backfilled automatically during `vignoble postinstall` (and after `vignoble update` installs a new binary on the current machine), or on demand via `vignoble plant --refresh <parcelle>|--all [--force]`. Every `saisonnier` and `cep` subcommand accepts `-P <parcelle>` / `--parcelle <parcelle>` (and `cep` and `vignoble visit` also accept `<parcelle>[:<cep>]`), resolving `<parcelle>` across `exact match` → `unique repository suffix` → `host key (<host> or host_alias, filtered by the current repository key when the host has two or more parcelles, and printing a stderr warning when a single-parcelle host holds another repository)` → `unique name prefix (<prefix>/<repo>)` → `remote [user@]host:path match` → `local filesystem path match` → `error`.

| Key | Type | Description |
| :--- | :--- | :--- |
| `host` | `string` (optional) | SSH destination (for example `"user@devbox"`). When omitted, the parcelle is a local repository on the current machine and `saisonnier -P <parcelle>` executes in-process against `path` with isolated repository configuration. |
| `path` | `string` | Local repository path (supports `~` and `${VAR:-default}`) or remote repository path on `host`. |
| `repo` | `string` (optional) | Canonical repository key (`<host>/<owner>/<name>`, for example `"github.com/owner/repo"` or `"gitlab.com/group/sub/name"`), recorded automatically from `origin` by `vignoble plant`, `vignoble postinstall`, or `vignoble plant --refresh <parcelle>\|--all` (or set by hand for forks and mirrors) for upcoming repository grouping. Recognizable remote Git URLs (`https://`, `http://`, `ssh://`, `git+ssh://`, `git://`, or scp-like `[user@]host:path`) normalize by lower-casing the host (`www.github.com` and `ssh.github.com` fold into `github.com`, and SSH host aliases in `ssh://`, `git+ssh://`, and `[user@]host:path` URLs resolve to their canonical `hostname` via `ssh -G`), dropping user credentials and port, and stripping trailing `/` and `.git` while preserving owner/repository case. Because missing keys are checked against the merged configuration (`config.toml` + `parcelles.toml`), a hand-written `repo` in `config.toml` is never shadowed by backfill or `plant --refresh`. Passing `--force` (`vignoble plant --refresh --force <parcelle>\|--all`) re-reads `origin` and writes the updated `repo` to `parcelles.toml`, which then takes precedence over `config.toml`; use `vignoble plant --refresh --force --all` (or a manual edit) when a recorded key becomes stale after `git remote set-url`, fork re-pointing, or SSH host alias changes. When a parcelle has no `origin`, an unparseable URL, or a local filesystem / `file://` `origin`, its effective repository key falls back at read time to the directory basename of `path` (always without `/`); this directory-name fallback is never stored in `parcelles.toml`, so a later `origin` can still be recorded. |
| `host_alias` | `string` (optional) | Custom host key override (recorded for upcoming host grouping) when multiple SSH `host` strings refer to the same machine. When omitted, the host key defaults to the short label of `host` (`user@devbox.corp` → `devbox`, keeping IPv4 and IPv6 literals intact), or `"local"` when `host` is unset. The parcelle name prefix (such as `work` in `work/web-ui`) is never used as a host key. |


