# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

<<<<<<< HEAD
### Fixed

- `saisonnier`: `logs --turn <N>` (snapshot and `--follow`) now counts turns correctly in `.session.jsonl` when an earlier turn produced no formatted output, shows the active running turn's session output even when its turn log holds only startup stderr, includes subagent transcripts, and formats assistant `errorMessage` events.
||||||| parent of 587fea2 (Improve vignoble skill worktree triggers and cep claim guidance)
=======
### Changed

- `vignoble`: Update the embedded `SKILL.md` frontmatter `description` and `cep` worktree pool guidance (`render_skill_md`) with situational worktree/checkout triggers, an explicit prohibition on raw `git worktree add`, `remove`, and `prune` commands (including inside `VIGNOBLE_SAISONNIER=1` sessions), and `cep claim` `--base <ref>` / `--print-path` usage for non-interactive agent sessions.
>>>>>>> 587fea2 (Improve vignoble skill worktree triggers and cep claim guidance)

## [0.7.2] - 2026-12-09

### Fixed

- `vignoble` / `cep` / `saisonnier`: Track the owning agent PID in `cep.state.<name>.pid` when `vignoble agent-state set` records an activity marker, automatically clear orphaned markers when the owning agent process is no longer alive, display the live agent PID on unlocked worktrees in `cep list` and `vignoble ui`, and surface why no free `cep` (including pooled `main`) is available across `saisonnier run`, `saisonnier enqueue`, `saisonnier resume`, `saisonnier list`, `saisonnier inspect`, `cep claim`, and `vignoble ui`.

## [0.7.1] - 2026-12-09

### Added

- `saisonnier` / `vignoble`: Add live in-place `--watch` (`-w`) and `--watch-interval <secs>` (default 10s, minimum 1s; implies `--watch`) refreshing in the alternate screen buffer (restoring the main screen and printing the final unclamped frame on `Ctrl+C`, with remote SSH TTY allocation on `saisonnier -P <parcelle> --watch`), add compact `--short` (`-s`) priority-ordered summaries with terminal-safe middle-ellipsized previews (`"head…tail"`), add `--status <status[,status...]>` (`running`, `working`, `blocked`, `waiting`, `paused`, `completed`, `no_changes` / `no-changes`, `dirty`, `failed`, `crashed`, `cancelled` / `canceled`, `queued`, `ready`, `held` / `hold`, `needs_fix` / `needs-fix` / `error`), `--attention` (`--needs-attention`), and `--unread` (`-u`) filtering applied before `--limit` truncation (retaining parent runs for actionable attached follow-ups), project `recent` runs and task/run metadata into `vignoble list` with `-f` / `--filter`, `-n` / `--limit <N>` (default 20), and `-a` / `--all`, and update Bash, Zsh, and Fish tab completions.

## [0.7.0] - 2026-12-07

### Added

- `vignoble`: `ui` host panel can update a host (same path as `update --host`).
- `vignoble`: `ui` host panel shows version, drift and reachability once per host; parcelle state loads on demand.
- `vignoble`: `update --host <h>` updates one machine.
- `vignoble`: `list --by host|repo`, `--host`, `--repo`; version and drift shown once per host.
- `vignoble` / `cep`: `<parcelle>:<cep>` completion lists remote ceps when an SSH ControlMaster connection is live.
- `saisonnier` / `vignoble`: session turns record host, repository and parcelle; shown in `inspect` and the UI.
- `vignoble`: `postinstall` backfills missing parcelle repository keys; new `plant --refresh [<parcelle>|--all] [--force]`.
- `vignoble`: parcelle entries accept `repo` and `host_alias`; `vignoble plant` records the repository key from `origin`.
- `saisonnier` / `vignoble`: Report blocking worktree branch collisions (`main worktree`, `locked`, or `uncommitted changes`) across `saisonnier tick` (`stderr` skip notes and `TickOutcome`), `saisonnier list` (`↳ waiting: ...`), `saisonnier inspect` (`Blocked:` metadata and `--json` `blocked_reason`), and `vignoble ui` (`blocked_reason` on queued tasks, `⏳ branch in use` badges, `⏳ Waiting on branch` inspector banner, and skip reasons in `/api/tick`, `/api/tasks/:id/run-now`, and `/api/tasks/:id/unhold` responses).
- `saisonnier`: Add multi-turn session history (`TurnKind`, `RunTurn`, and `RunReceipt.turns` with lossless Turn 1 synthesis for pre-existing receipts), `Turns (N)` and `Pending follow-up` sections in `saisonnier inspect`, `-t` / `--turn <N|turn-id>` in `saisonnier logs` (with shell completions across Bash, Zsh, and Fish), and attached follow-up task resolution in `saisonnier list`, `saisonnier wait`, and `saisonnier cancel`.
- `vignoble`: Expose `turn_count` and `pending_task` on `/api/state` (deduplicating attached same-session follow-up tasks from top-level `queued`) and per-turn `TurnDetailView` entries (`turns`) plus `pending_task` on `/api/runs/:id`, and add sidebar turn count and follow-up status badges, a Turn selector bar (`All Turns (Cumulative)`, `Turn 1..N`, `Queued Follow-up`), and inline pending follow-up actions (**Edit**, **Hold / Unhold**, **Run Now**, **Cancel**) in `vignoble ui`.

### Changed

- `vignoble`: `ui` parcelle picker is grouped by repository (current first) with a host toggle.
- `vignoble`: `update --all` updates each host once, deduplicated by host key.
- `vignoble` / `cep` / `saisonnier`: `-P <host>` picks the parcelle on that host for the current repository; warns when a single-parcelle host holds another repository.
- `saisonnier`: Reopen existing `RunReceipt` sessions in place on same-branch continuations (`send`, `resume`, `unhold`, `enqueue -c`, `run -c`, and Web UI follow-ups) while preserving Turn 1's `start_sha` for cumulative session commits and status, and fork a new `RunReceipt` only when `-c <target> -b <new-branch>` targets a different branch.
- `vignoble`: Swap the two lines on the right side of the `vignoble ui` top header so action controls (`Worktree Pool`, `Tick Queue`, `Clean Completed`, `+ Enqueue Task`) appear above the status pills (`Active`, `Queued`, `Free Ceps`), and show a hover tooltip on the `🌱 Plant` button explaining parcelle enrollment (`Enroll this parcelle (repository + machine) so you can see its status from anywhere on this host.`).

### Fixed

- `vignoble` / `cep` / `saisonnier`: Canonicalize OpenSSH host aliases in SSH Git remote URLs via `ssh -G` when computing repository keys and GitHub `origin` repositories.
- `saisonnier` / `cep`: Preserve ANSI colors on user-facing remote SSH `-P` / `--parcelle` relays when local `console::colors_enabled()` is true by prefixing the remote command with `CLICOLOR_FORCE=1`, while omitting `CLICOLOR_FORCE=1` when output is piped, `NO_COLOR` / `CLICOLOR=0` is set, or non-interactive `--print-path` / `api-oneshot` RPCs run, and stripping `CLICOLOR_FORCE` before spawning `tmux` sessions or coding-agent subprocesses.
- `vignoble`: Add a hover-intent close delay and unclipped hover bridge to GitHub PR pill tooltips in `vignoble ui` so moving the pointer from a `#<number>` PR pill into its tooltip keeps the tooltip open while hovered.

## [0.6.2] - 2026-12-04

### Added

- `saisonnier` / `vignoble`: Format subagent launch tool calls (`subagent`, `Task`, `Agent`) as `[subagent:<agent>] <label>` (and management actions as `[subagent] <action> <id>`), interleave and live-stream companion subagent `.jsonl` transcripts (`<run-id>.session/*/run-*/session.jsonl` and `<session_id>/subagents/*.jsonl`) indented beneath their parent launch line across `saisonnier logs [-f]`, `saisonnier inspect`, and `vignoble ui`, copy and clean `.session` companion directories on continuation and receipt removal, and render subagent log sections as collapsible `<details>` blocks in the `vignoble ui` Logs tab.

## [0.6.1] - 2026-12-04

### Fixed

- `git-core` / `sarment`: Require exact ref verification (`git show-ref --verify --quiet`) in `GitRunner::branch_exists` and pass `--verify --quiet` to `git rev-parse --symbolic-full-name` in `guess_upstream` so nested refs ending in `/<stage>` (such as `refs/remotes/origin/<service>/staging`) and matching working-tree paths are not mistaken for top-level stage branches.

## [0.6.0] - 2026-12-04

### Added

- `saisonnier`: Add `-c` / `--continue-from <TARGET>` to `saisonnier run` (including `--print` delegation and `-P` / `--parcelle` SSH relay) to start or queue an interactive continuation inheriting the parent run's branch, base, profile, model, labels, title, session, and paused stash, and forward `${SAISONNIER_PROMPT:+"$SAISONNIER_PROMPT"}` in built-in `resume` templates.
- `saisonnier` / `vignoble`: Surface `QueuedTask.last_error` (`⚠ [needs fix]`) across `saisonnier list`, `saisonnier inspect`, and `vignoble ui` (card badge and task error banner), clear `last_error` on `edit`, `unhold`, and Web UI run-now actions, and default Web UI resume `branchAction` to `"detach_holder"` when `branch_holder_can_detach` is true so resumed sessions stay on the original branch.
- `saisonnier` / `vignoble`: Auto-snapshot uncommitted tracked, staged, and untracked changes to `refs/vignoble/paused/<run_id>` and release the `cep` worktree when a run finishes as `dirty`, `failed`, or `crashed` (and auto-release clean `failed` / `crashed` worktrees), support in-place `cep` handoff and stash restoration on any `continue_from` or `resume` run, fall back to the latest run receipt when targeting an unlocked `<cep>`, allow `saisonnier send <target> "<prompt>" [-w]` to automatically enqueue and tick a continuation run when the target run is not currently running, and add a direct **"Continue / Retry on `<branch>`"** composer with a **"🔁 Retry failed turn"** button on the Overview tab in `vignoble ui`.
- `vignoble`: Add active-run hold controls (**"⏸ Hold & Release Cep"** and **"⏸ Hold Now"**), `POST /api/runs/<id>/hold` (and `/pause`), `"⏸ paused"` status badge and filter chip, and stashed diff review (`git stash show --include-untracked`) in `vignoble ui`.
- `saisonnier` / `vignoble`: Support pausing active workers with `saisonnier hold` (alias `saisonnier pause`, `--now` / `--immediate`, `--timeout <secs>`, `--no-tick`), snapshotting uncommitted staged, unstaged, and untracked changes to `refs/vignoble/paused/<run_id>`, releasing the `cep` worktree back to the pool, re-queuing a held continuation task, and restoring the worktree snapshot and agent session across `cep` worktrees on `saisonnier unhold` or `saisonnier resume`.

### Changed

- `git-core` / `saisonnier` / `vignoble`: Snapshot paused and released `saisonnier` worktrees into 1-parent commits under `refs/vignoble/paused/<run_id>` using a throwaway `GIT_INDEX_FILE` and `git commit-tree` without touching `refs/stash` or acquiring `stash.lock`, restore 1-parent snapshot commits via `git restore --source=<sha> --worktree -- .` (with 3-way `git cherry-pick --no-commit` fallback when `HEAD` moved and `<sha>^2` fallback to `git stash apply` for legacy stash commits), and render both 1-parent snapshot diffs and legacy stash diffs in `vignoble ui`.
- `saisonnier`: Recreate deleted local branches at `resolve_resume_commit_ref` (`end_sha`) by default on `saisonnier resume`, automatically detach clean unlocked linked `cep` worktrees holding the target branch, add `--detach-holder`, and make detaching a clean `main` worktree the default interactive prompt option instead of detached `HEAD`.
- `saisonnier` / `git-core`: Make `saisonnier cancel` auto-stash uncommitted changes to `refs/vignoble/paused/<run_id>` and release the `cep` worktree back to the pool by default (capturing `tmux` scrollback and waiting with `tick.lock` released for process exit), add `--no-release` (`--keep-cep`) using a `saisonnier:keep:<run_id>` lock reason and `--no-tick`, keep `--release` as a hidden backwards-compatible flag, and reconcile orphaned `cancelled` worktree locks while respecting `saisonnier:keep:` locks.

### Fixed

- `cli-core` / `saisonnier` / `cep` / `vignoble`: Trap `INT` (`trap : INT;`) in the outer `/bin/sh -c` SSH command wrapper so remote `SIGINT` termination reports exit status `0` or `130` instead of OpenSSH `255`, treat interactive TTY relay exit status `130` (`SIGINT`) as a clean user cancellation, catch `SIGINT` via `SigintGuard` in `saisonnier logs -f`, `saisonnier attach`, and `saisonnier resume` (when following an active one-shot run) to flush pending output and print the detach notice without stopping the worker, and allocate a remote PTY when `saisonnier wait -P` runs in a terminal so `Ctrl-C` stops the `wait` poller cleanly while leaving workers running.
- `cli-core` / `vignoble` / `cep` / `saisonnier`: Share and apply `tmux -L <socket>` server options (`@continuum-restore off`, `@continuum-save-interval 0`, `@workspaces-restore-state ready`, `@resurrect-dir /dev/null`, `extended-keys on`, `extended-keys-format csi-u`, `set-clipboard on`, `allow-passthrough on`, and `terminal-features`) when starting or attaching to remote sessions via `vignoble visit` or `cep cd` / `claim` so `tmux-continuum` and `tmux-resurrect` cannot hijack remote visit sessions.
- `saisonnier` / `vignoble` / `cep`: Probe `infocmp` before local and remote `tmux` invocations and replace unsupported or invalid `$TERM` values with the first available terminfo entry in `xterm-256color`, `tmux-256color`, `screen-256color`, or `xterm`.
- `saisonnier` / `vignoble`: Keep live `tmux` sessions intact on spawn, heal non-`Running` receipts with a live `tmux` session back to `Running` on `saisonnier resume` and `attach` (re-locking `receipt.cep` on `receipt.branch` and restoring `🤖`), and prefer structured `.session.jsonl` transcripts over raw `tmux capture-pane` output in `saisonnier logs`, `saisonnier inspect`, `vignoble ui`, and `receipt.summary` while still capturing scrollback on pre-turn startup crashes.
- `saisonnier`: Re-verify receipt cancellation status and worktree lock ownership after `exec` terminal hooks before releasing a `cep`, guard post-release inline `tick` against recursive re-entry, append resumed session logs with a separator header instead of truncating prior logs, and omit `SAISONNIER_CONTINUE_FROM` when no prior session file exists on disk.
- `saisonnier`: Rewrite old worktree paths in migrated `.jsonl` session transcripts when continuing or resuming across different `cep` worktrees, allow `saisonnier resume` to fall back to any free pool `cep` when the original worktree no longer exists, copy companion `<session_id>/` directories in `~/.claude/projects/<slug>/`, and preserve mid-session `/model` changes via `extract_last_session_model_from_jsonl`.
- `saisonnier`: Hold `tick.lock` continuously across `saisonnier clean` and skip `cancelled`, `dirty`, `failed`, and `crashed` runs that still have unapplied stashed changes (`refs/vignoble/paused/<run_id>`) on `clean --all` unless `--force` is passed.
- `saisonnier`: Exclude `❓` (`AGENT_BLOCKED_SYMBOL`) and in-flight background tool calls (`run_in_background` and `Monitor`) from cooperative `saisonnier hold` checkpoints, finalize remaining targets when one target fails in multi-target `hold`, and persist `fallback_task` to `queue/` in `finalize_paused_run`.
- `saisonnier`: Guard `saisonnier send` against active `🤖` (`AGENT_WORKING_SYMBOL`) turns before dispatching input to a live `tmux` session.
- `cli-core`: Add `ConnectTimeout=10`, `ServerAliveInterval=15`, and `ServerAliveCountMax=3` to interactive SSH commands and reset terminal escape modes (`TERMINAL_RESET_SEQ` + `stty sane`) after TTY SSH sessions exit.
- `saisonnier`: Preserve `refs/vignoble/paused/<parent_id>` and `parent.paused_stash_sha` when cancelling a queued continuation or follow-up task whose parent `RunReceipt` still exists on disk and owns that stash.
- `cep` / `saisonnier` / `vignoble`: synchronize worktree stash operations via `<git-common-dir>/vignoble/stash.lock`, snapshot dirty `saisonnier` worktrees to `refs/vignoble/paused/<run_id>` and stash dirty manual worktrees to `refs/stash` on `cep release -f` (without `--keep-branch`), backfill `paused_stash_sha` and preserve `dirty` status when a paused stash exists, filter dirty unlocked worktrees in `find_free_ceps`, reserve `parent.cep` for ready continuation tasks ahead of FIFO backlog tasks, and perform continuation enqueue mutations atomically under `tick.lock`.
- `vignoble` / `saisonnier`: set `FD_CLOEXEC` on the saved stdout descriptor in `vignoble api` so detached `tmux` servers and background git hook processes do not hold remote SSH RPC pipes open, return `200 OK` with updated state when `POST /api/tasks` enqueues a task even if the post-enqueue tick warns, and close the `vignoble ui` Enqueue modal reliably on completion.

## [0.5.4] - 2026-12-03

### Added

- `vignoble` / `cep` / `saisonnier`: add two-stage shell tab completion (`key:`, then `key:value`) for existing queued-task and run-receipt labels across all `saisonnier` `-f` / `--filter` and `-l` / `--label` flags (including top-level `saisonnier -f` / `--filter`) and `saisonnier label` positional arguments, add registered parcelle completion across `-P` / `--parcelle` and `vignoble list|uproot|visit` (including `<local-parcelle>:<cep>`), and bind completions to `-dev` and `-debug` suite binaries in Bash, Zsh, and Fish (`vignoble shell-init --with-completion`).

### Changed

- `vignoble`: make the run ID in `vignoble ui` Cep Worktree Pool lock reasons (`saisonnier:<run_id>` and `saisonnier:resume:<run_id>`) clickable to open that run in the main inspector.

### Fixed

- `vignoble`: show a loading spinner and status message in the `vignoble ui` left sidebar (and placeholder `…` counts in the topbar) while parcelle state data is not yet available instead of rendering misleading empty sections.

## [0.5.3] - 2026-12-02

### Added

- `vignoble`: add a per-group `🧹` clean icon button to `vignoble ui` sidebar label group headers to remove `completed` and `no_changes` runs in that group.
- `vignoble`: add two-stage key and value autocomplete for existing labels across all label input fields in `vignoble ui`.
- `vignoble` / `saisonnier`: add a post-install onboarding walkthrough to the `Quick Start` sections in `README.md` and `crates/saisonnier/README.md`.

### Changed

- `vignoble`: make `vignoble ui` responsive across narrow and mobile viewports with master-detail queue/inspector pane navigation (`← Queue & Runs`), wrapping header/toolbar/card controls, horizontally scrollable inspector tabs, single-column form and metadata grids, and viewport-constrained modals.
- `saisonnier`: configure `extended-keys on` (`extended-keys-format csi-u`), `set-clipboard on`, `allow-passthrough on`, and `terminal-features` (`*:clipboard`, `xterm-kitty:extkeys`, `screen*:extkeys`, `tmux*:extkeys`) on the managed `tmux -L vignoble` server, and set `PI_CLIPBOARD_OSC52 = "1"` by default in `[saisonnier.profiles.pi.env]`.

### Fixed

- `vignoble`: make `#<number>` PR badges in `vignoble ui` sidebar run cards and the run inspector header clickable `<a>` links that open the GitHub PR in a new tab without intercepting sidebar card selection, and render Markdown links and raw `http(s)://` URLs in worker summaries, task prompts, and commit subjects as clickable links.
- `vignoble` / `saisonnier`: decouple `/api/parcelles` discovery from `/api/state` polling and parcelle switching in `vignoble ui`, skip redundant state reloads when inspecting already-seen runs, reuse canonicalized local parcelle paths during discovery and routing, and skip `.jsonl` / `.log` transcript rescans and `tmux has-session` checks for terminal receipts during `saisonnier` reconciliation.

## [0.5.2] - 2026-12-02

### Changed

- `saisonnier`: support queued and on-hold task targets, multiple `<target>...` arguments, `-f` / `--filter` (`-l` / `--label`) label filtering, and `--first` (`--any`) in `saisonnier wait`.

## [0.5.1] - 2026-12-01

### Changed

- `saisonnier`: make `saisonnier attach` and `saisonnier resume` automatically stream live logs (`logs -f`) when targeting an active non-interactive one-shot (`enqueue` / `run -p`) run instead of attaching to a blank `tmux` pane.

### Fixed

- `saisonnier` / `cep`: disable `tmux-continuum` / `tmux-resurrect` auto-restore on the `vignoble` tmux socket, replace stale duplicate tmux sessions when resuming finished runs, and ignore dead or resurrected panes when checking session liveness.
- `vignoble` / `cep` / `saisonnier`: pass `--no-optional-locks` to read-only `git status` and working-tree `git diff` queries, retry transient `index.lock` contention during worktree branch and detached checkouts, and wait for in-flight `vignoble ui` polls to finish before scheduling the next poll.

## [0.5.0] - 2026-12-01

### Added

- `cli-core` / `vignoble` / `cep` / `saisonnier`: Resolve registered parcelles by remote `[user@]host:path` (exact path, relative/`~` path suffix, or derived `<short-host>/<repo>` fallback) and local filesystem path (`.`, `..`, `~/...`, relative, or linked worktree paths) without an SSH round-trip, and default `vignoble uproot` (`rm`) target to `.`.
- `saisonnier` / `vignoble`: Automatically extract and normalize GitHub Pull Request URLs (`pr_urls`) from session transcripts, worker logs, and lifecycle hook outputs (ignoring `role == "user"` task prompts and filtering by `origin` `<owner>/<repo>` when configured), persist them live during reconciliation and at run/hook completion, display `PRs` in `saisonnier inspect`, and render `#<number>` GitHub PR tags in `vignoble ui` (with a link + copy hover popover in the run inspector).
- `cep` / `saisonnier` / `vignoble`: Add per-clone `cep.use-main-worktree` Git config storage, `cep main [--enable|--disable] [-P <parcelle>]`, `vignoble plant [--use-main|--no-use-main]` (with a first-time interactive prompt when unset), `POST /api/worktrees/main-pool` and a Worktree Pool drawer toggle in `vignoble ui`, `(main, pooled)` status in `cep list` and `vignoble list`, and atomic `<git-common-dir>/vignoble/main.locked` locking so both `cep claim` and `saisonnier` can claim the main repository checkout after free linked `cep` worktrees when unlocked, clean, and unmarked.
- `saisonnier` / `vignoble`: Export `SAISONNIER_BASE` and the `{base}` template placeholder in worker commands, per-profile environment variables (`[saisonnier.profiles.<name>.env]`), and lifecycle hooks (`[saisonnier.hooks]`).
- `vignoble` / `cep`: Add `vignoble` (default 0-arg command) and `vignoble list` (`ls`) `[<parcelle>] [--json]` to query the implicit current repository and all registered local and remote parcelles in parallel, displaying `<parcelle>:<cep>` rows, branch sync symbols, lock reasons, active `saisonnier`/`tmux` status, live agent markers (`🤖`/`💬`/`❓`), version drift badges, and `🔒 SSH auth required` hints.
- `vignoble`: Add `vignoble plant [--name <name>] [--sync-config] [-y|--yes] [<path|[user@]host:path>]` and `vignoble uproot <parcelle>` (`rm`) to manage `~/.config/vignoble/parcelles.toml` for local and remote SSH repositories, resolving the canonical main repository root locally or over SSH (expanding `~` and linked worktrees), checking remote `vignoble` and `tmux` availability with optional `install.sh` + `vignoble plugin install all` bootstrap, and syncing `~/.config/vignoble/repos/<repo>.toml` with unified diff and overwrite confirmation when `--sync-config` is passed.
- `vignoble` / `cep`: Add `vignoble visit <parcelle>[:<cep>] [--claim] [--create]`, add `-P` / `--parcelle <parcelle>` and `<parcelle>[:<cep>]` target support across `cep` (`list`, `create`, `cd`, `claim`, `detach`, `release`, `remove`) with zero-repo execution and single-shot interactive `ssh -t` + `tmux -L vignoble` attachment, and extend `vignoble shell-init` (Bash, Zsh, Fish) to wrap `vignoble` (`visit`) and `cep` (`cd`, `claim`).
- `vignoble` / `cli-core`: Extend `vignoble update` with `-P` / `--parcelle <parcelle>` and `--all` (mutually exclusive) to update or check `vignoble` (`vignoble update --yes [--check] [<version>]`) on a target parcelle or across all unique remote parcelle hosts in parallel over SSH.
- `vignoble`: Make `vignoble ui` multi-parcelle aware with zero-repo startup, unplanted current repository detection and one-click `POST /api/parcelles/plant`, a header parcelle selector, opaque parcelle ID routing (`?parcelle=<id>` / `X-Vignoble-Parcelle: <id>`, in-process locally or via `ssh <host> vignoble api --cwd <remote_path>` remotely), version drift and `🔒 SSH auth required` banners, and `-P <parcelle>` injection in copyable CLI commands.
- `saisonnier`: Populate `end_sha` and fire `on_failed` / `post_run` (or `on_completed`) lifecycle hooks once during receipt reconciliation (`running -> crashed` and external `dirty` / `no_changes` -> `completed` transitions) without deadlocking `tick.lock` when hooks invoke `saisonnier` commands.
- `saisonnier` / `vignoble`: Add `[saisonnier.hooks]` lifecycle hooks (`pre_run`, `on_completed`, `on_failed`, `post_run`) with cascading config merging, extended `{...}` template placeholders and `SAISONNIER_*` environment variables, and pre-tick `on_completed` / `post_run` execution so tasks unheld or enqueued by a hook are immediately drained.
- `saisonnier` / `vignoble`: Centralize multi-value labels into a structured `Labels` type (`BTreeMap<String, Vec<String>>`) with backwards-compatible deserialization from legacy comma-separated strings, support comma-separated multi-value `-l` label specs (`k:v1,v2`, `+k:v1,v2`, `-k:v1,v2`) and OR/IN `-f` filter values (`-f k:v1,v2` and `-f -k:v1,v2`) across the CLI and `vignoble ui`, place multi-value items into each matching sidebar label group, and preserve multi-value labels on `POST /api/tasks` and follow-up `POST /api/runs/:id/resume` requests.
- `saisonnier`: Add `-f` / `--filter <FILTER>` batch filtering to `saisonnier clean` (`rm`, `prune`), `saisonnier label`, and `saisonnier edit`, and support multiple targets plus `-f` / `--filter <FILTER>` on `saisonnier cancel` (`stop`) and `saisonnier label`.
- `cli-core` / `saisonnier` / `cep`: Load `~/.config/vignoble/parcelles.toml` alongside global configuration, add `-P` (`--parcelle`) with 4-step short-name resolution across all `saisonnier` and `cep` subcommands, execute local parcelles (`host = None`) in-process with isolated target repository configuration, and give `[repos."<parcelle-name>"]` and `repos/<parcelle-name>.toml` precedence over `[repos."<repo-basename>"]`.

### Changed

- `saisonnier`: Centralize target and label-filter resolution across `list`, `hold`, `unhold`, `cancel`, `clean`, `label`, and `edit`, unify CLI filtering around `-f` / `--filter <FILTER>` (with `-l` / `--label <SPEC>` reserved for label mutations), change `saisonnier edit --file` short flag from `-f` to `-F`, and use `--force` (without `-f`) on `saisonnier clean`.

### Fixed

- `saisonnier` / `git-core`: Make `unlock_worktree` idempotent, retry `detach_worktree_head` on transient `index.lock` contention, keep `cep` worktrees locked until `on_completed` and `post_run` hooks finish while scoping `tick.lock` out of hook and recursive `--inline` tick execution, self-heal orphaned `saisonnier:<run_id>` locks on `completed` and `no_changes` receipts during reconciliation when clean and at `end_sha`, and restrict released-branch reconciliation strictly to unsuperseded `dirty` runs.

## [0.4.0] - 2026-11-30

### Added

- `saisonnier` / `vignoble`: Replace hardcoded agent enums with declarative TOML agent definitions (`defaults.toml`), add built-in support for Codex (`codex`), OpenCode (`opencode`), and Mistral Vibe (`vibe`) alongside Pi (`pi`) and Claude Code (`claude`), enforce strict schema and multi-agent parity tests, and prompt on first interactive run to choose and persist `default_profile` in `~/.config/vignoble/config.toml`.
- `saisonnier` / `vignoble`: Preserve multi-line worker summaries from session transcripts and final logs across `saisonnier inspect` and `vignoble ui`, with a foldable summary card in the review tab.
- `saisonnier` / `vignoble`: Continue parent worker sessions on follow-up tasks (`saisonnier enqueue -c` / `--continue-from`, `continue_from:` in `$EDITOR`, and `vignoble ui` follow-up actions), inheriting branch, profile, model, and labels and copying the parent `.session.jsonl` transcript into the new run.
- `saisonnier` / `vignoble`: Support custom titles on queued tasks and runs (`-t` / `--title` on `enqueue`, `run`, and `edit`, `title:` in `$EDITOR`, `SAISONNIER_TITLE` in worker environments, `saisonnier list` / `inspect` output, and inline title editing in `vignoble ui`).

## [0.3.3] - 2026-11-30

## [0.3.2] - 2026-11-30

### Added

- `saisonnier` / `vignoble`: Wrap `saisonnier resume` inside the `saisonnier exec` lifecycle so resumed sessions automatically update their receipt, release clean worktrees on exit, and drain the queue.
- `saisonnier` / `cep`: Resolve targets across `resume` (`attach`), `inspect`, `logs`, and `cancel` by `cep` name, branch name, or `run_id`/`task_id` prefix, and support zero-argument `saisonnier attach` / `resume` smart target selection.
- `saisonnier` / `vignoble`: Host worker PTYs on a dedicated `tmux -L vignoble` socket with `Ctrl-\` prefix-free detach, `saisonnier detach` (`/detach` and `/vignoble:detach` agent commands), and live `👀 attached` / `detached` tracking.
- `saisonnier`: Add interactive `saisonnier run [-d] [prompt]` (`[saisonnier.profiles.<name>].interactive`), `saisonnier send` (`prompt`) for injecting prompts into live workers, `saisonnier wait` (`--until blocked|waiting|finished`), unwrapped `tmux capture-pane -p -J` log capture, and attention-prioritized `saisonnier list` ordering.
- `saisonnier` / `vignoble`: Enforce the same-`cep` session history constraint in `saisonnier resume` (removing `--any-cep`), distinguish missing or busy `cep` errors from Git branch errors, and support interactive and flag-based branch recovery (`--recreate-branch`, `--detach`, `-b <branch>`, and `vignoble ui` branch recovery controls) when a finished run's branch was deleted or is checked out in another worktree.

### Changed

- `vignoble` / `saisonnier`: Delegate `vignoble ui` task and run mutations (`POST /api/tasks/:id/hold`, `POST /api/tasks/:id/unhold`, `PUT`/`PATCH /api/tasks/:id`, `PATCH /api/tasks/:id/labels`, `PATCH /api/runs/:id/labels`, and `POST /api/runs/:id/resume`) directly to `saisonnier::commands::*` so UI mutations share CLI execution paths (including automatically triggering `tick` when unholding a task).

## [0.3.1] - 2026-11-30

### Added

- `saisonnier` / `vignoble`: Add `key:value` labels for tasks and runs (`-l` / `--label` on `enqueue`, `edit`, and `list`, `saisonnier label`, `$EDITOR` directives, `SAISONNIER_LABELS`, and label chips, filtering, and group-by in `vignoble ui`).
- `saisonnier` / `vignoble`: Add task hold and unhold support (`saisonnier enqueue -H`/`--hold`, `saisonnier hold`, `saisonnier unhold`, `saisonnier edit --hold`/`--unhold`, `saisonnier list --held`/`--ready`, and UI hold controls).

## [0.3.0] - 2026-11-29

### Added

- `vignoble`: Launch a local web UI with `vignoble ui` (`--port`, `--no-open`) to manage the `saisonnier` task queue, monitor your `cep` worktree pool, inspect live and finished runs (commits, diffs, and logs), and resume tasks with follow-up prompts.
- `saisonnier`: Support per-profile environment variable maps via `[saisonnier.profiles.<name>.env]` (with `{run_id}`, `{prompt_file}`, `{branch}`, `{cep}`, `{path}`, `{session_path}`, `{session_id}`, and `{model}` placeholder expansion) that merge across cascading config files without clearing built-in `run` or `resume` commands.
- `saisonnier`: Stream live agent activity (assistant responses, tool calls, and results) in `saisonnier logs` and `saisonnier inspect` while a Pi or Claude Code worker is still running, instead of waiting for the run to finish.

### Fixed

- `saisonnier`: Reconcile crashed workers automatically when viewing or following logs with `saisonnier logs` / `saisonnier logs -f`, releasing the worktree when an unresumable run exits unexpectedly.
- `saisonnier`: Pass session details and model overrides reliably when resuming a Pi or Claude Code run inside `tmux` (`saisonnier resume --tmux`).

## [0.2.0] - 2026-11-29

### Added

- `saisonnier`: Autonomous coding-agent task queue and worker runner across `cep` worktree pools (`list`, `enqueue`, `edit`, `cancel`, `clean`, `logs`, `inspect`, `resume`, `tick`), supporting detached `tmux` or `--inline` execution, configurable agent profiles (`pi`, `claude`), model defaults and `-m` / `--model` CLI overrides, remote SSH `--parcelle` execution, automatic worktree lifecycle management, and attention markers (`✨` unread finished runs, `💬` `no_changes` zero-commit runs, and `❓` blocked on user input/permission).
- `saisonnier` / `cli-core`: Render Markdown in `saisonnier logs` (with streaming code-fence buffering in `-f` follow mode and `--raw` bypass) and `saisonnier inspect`, automatically adapting to light and dark terminal backgrounds.
- `vignoble` / `cep`: Add `saisonnier` to multicall dispatch, `postinstall` symlinks (`saisonnier`, `saisonnier-dev`, `saisonnier-debug`), and `shell-init --with-completion` tab completions, and guard `cep claim`, `cep detach`, and `cep release` inside `saisonnier`-managed sessions (`VIGNOBLE_SAISONNIER=1`).
- `cep` / `sarment`: Accept multiple arguments in `cep rm` (`cep remove`) for batch worktree removal and add `sarment rm` (`sarment remove`) to delete one or more local branches in batch.

### Fixed

- `git-core` / `sarment` / `cep`: Stop treating a base-ref upstream (such as `origin/main` inherited from `git checkout -b <branch> origin/main`) as a remote branch for `<branch>`, pass `--no-track` when `cep` creates a branch from a base ref, and only prompt to delete `<remote>/<branch>` in `sarment clean` when that remote branch exists.

## [0.1.3] - 2026-11-27

### Fixed

- `git-core` / `sarment`: Support stage branches on secondary git remotes (such as `deploy/prod` and `deploy/preprod`), fetch configured secondary stage branches automatically, and protect local reference branches when stage targets use `<remote>/<branch>` names.

## [0.1.2] - 2026-11-27

### Changed

- `cep` / `vignoble`: Automatically `cd` into the claimed worktree on interactive `cep claim` (recording `cep cd -` history), add `--no-cd`, and write `cep claim` status messages to `stderr`.
- `git-core` / `cep` / `sarment`: Avoid scanning all `refs/remotes/origin` refs when collecting local branch sync status and batch `cep list` branch and agent-marker lookups for faster execution in large repositories.

## [0.1.1] - 2026-11-27

## [0.1.0] - 2026-11-26

### Added

- `vignoble`: Suite management CLI (`update`, `postinstall`, `shell-init`, `plugin`, and multicall dispatch for `sarment` and `cep`).
- `sarment`: Branch stage status and cleanup CLI (`all`, `list`, `clean`) with cascading `.vignoble` configuration.
- `cep`: Long-living, reusable git worktree pool manager (`list`, `create`, `cd`, `detach`, `claim`, `release`, `remove`).

[Unreleased]: https://github.com/themouette/vignoble/compare/v0.7.2...HEAD
[0.7.2]: https://github.com/themouette/vignoble/compare/v0.7.1...v0.7.2
[0.7.1]: https://github.com/themouette/vignoble/compare/v0.7.0...v0.7.1
[0.7.0]: https://github.com/themouette/vignoble/compare/v0.6.2...v0.7.0
[0.6.2]: https://github.com/themouette/vignoble/compare/v0.6.1...v0.6.2
[0.6.1]: https://github.com/themouette/vignoble/compare/v0.6.0...v0.6.1
[0.6.0]: https://github.com/themouette/vignoble/compare/v0.5.4...v0.6.0
[0.5.4]: https://github.com/themouette/vignoble/compare/v0.5.3...v0.5.4
[0.5.3]: https://github.com/themouette/vignoble/compare/v0.5.2...v0.5.3
[0.5.2]: https://github.com/themouette/vignoble/compare/v0.5.1...v0.5.2
[0.5.1]: https://github.com/themouette/vignoble/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/themouette/vignoble/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/themouette/vignoble/compare/v0.3.3...v0.4.0
[0.3.3]: https://github.com/themouette/vignoble/compare/v0.3.2...v0.3.3
[0.3.2]: https://github.com/themouette/vignoble/compare/v0.3.1...v0.3.2
[0.3.1]: https://github.com/themouette/vignoble/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/themouette/vignoble/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/themouette/vignoble/compare/v0.1.3...v0.2.0
[0.1.3]: https://github.com/themouette/vignoble/compare/v0.1.2...v0.1.3
[0.1.2]: https://github.com/themouette/vignoble/compare/v0.1.1...v0.1.2
[0.1.1]: https://github.com/themouette/vignoble/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/themouette/vignoble/releases/tag/v0.1.0
