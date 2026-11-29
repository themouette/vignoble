# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- `saisonnier`: Support per-profile environment variable maps via `[saisonnier.profiles.<name>.env]` (with `{run_id}`, `{prompt_file}`, `{branch}`, `{cep}`, `{path}`, `{session_path}`, `{session_id}`, and `{model}` placeholder expansion) that merge across cascading config files without clearing built-in `run` or `resume` commands.
- `saisonnier`: Stream live agent activity (assistant responses, tool calls, and results) in `saisonnier logs` and `saisonnier inspect` while a Pi or Claude Code worker is still running, instead of waiting for the run to finish.

### Fixed
- `saisonnier`: Reconcile crashed workers automatically when viewing or following logs with `saisonnier logs` / `saisonnier logs -f`, releasing the worktree when an unresumable run exits unexpectedly.
- `saisonnier`: Pass session details and model overrides reliably when resuming a Pi or Claude Code run inside `tmux` (`saisonnier resume --tmux`).

## [0.2.0] - 2026-11-29

### Added
- `saisonnier`: Autonomous coding-agent task queue and worker runner across your `cep` worktree pool (`list`, `enqueue`, `edit`, `cancel`, `clean`, `logs`, `inspect`, `resume`, `tick`), with background `tmux` or `--inline` execution, built-in Pi and Claude Code profiles, configurable model defaults and `-m` / `--model` overrides, remote SSH `--parcelle` execution, and run attention markers (`✨` unread finished runs, `💬` runs that finished with no commits, and `❓` runs waiting for user input or permission).
- `saisonnier`: Render terminal Markdown in `saisonnier logs` (including live `-f` follow mode, with `--raw` for plain text) and `saisonnier inspect`, automatically adapting to light and dark terminal themes.
- `cep` / `saisonnier`: Automatically start queued `saisonnier` tasks when freeing a worktree with `cep release` (or pass `--no-tick` to skip), and prevent accidental `cep claim`, `cep detach`, or `cep release` commands inside active `saisonnier` worker sessions.
- `vignoble`: Set up `saisonnier` commands and shell tab completions alongside `cep` and `sarment` in `vignoble postinstall`, `vignoble update`, and `vignoble shell-init --with-completion`.
- `cep` / `sarment`: Remove multiple worktrees at once with `cep rm` (`cep remove`) and delete multiple local branches at once with `sarment rm` (`sarment remove`).

### Fixed
- `cep` / `sarment`: Do not treat the base branch (such as `origin/main`) as the remote branch for newly created feature branches in `cep`, and only prompt to delete a remote branch in `sarment clean` when that branch exists on the remote.
- `sarment`: Exclude detached `HEAD` states from local branch listings and stage views.

## [0.1.3] - 2026-11-27

### Added
- `cep` / `sarment` / `vignoble`: Show status symbol and agent icon legends in `cep --help` and `sarment --help`, and display agent icons (`π` for Pi, `✳` for Claude Code) in `vignoble plugin` commands.

### Fixed
- `sarment`: Support deployment stages hosted on secondary remotes (such as `deploy/prod` and `deploy/preprod`), fetch configured secondary remotes automatically, and protect local branches that share a stage name from cleanup.

## [0.1.2] - 2026-11-27

### Changed
- `cep`: Automatically switch your shell into the claimed worktree on interactive `cep claim` (updating `cep cd -` history), and add `--no-cd` to stay in the current directory.
- `cep` / `sarment`: Speed up `cep list` and `sarment` branch status checks in repositories with many remote branches.

## [0.1.1] - 2026-11-27

## [0.1.0] - 2026-11-26

### Added
- `cep`: Reusable git worktree pool manager (`list`, `create`, `cd`, `detach`, `claim`, `release`, `remove`) with grape-variety worktree names, branch locking, and active coding-agent indicators.
- `sarment`: Branch stage progression and cleanup CLI (`all`, `list`, `clean`) that tracks local branches across deployment stages and safely cleans up merged branches without deleting branches checked out in a worktree.
- `vignoble`: Suite installer and manager (`update`, `postinstall`, `shell-init`, `plugin`) with shell navigation, tab completions, cascading global and per-repository configuration, and interactive plugin setup for Pi and Claude Code.

[Unreleased]: https://github.com/themouette/vignoble/compare/v0.2.0...HEAD
[0.2.0]: https://github.com/themouette/vignoble/compare/v0.1.3...v0.2.0
[0.1.3]: https://github.com/themouette/vignoble/compare/v0.1.2...v0.1.3
[0.1.2]: https://github.com/themouette/vignoble/compare/v0.1.1...v0.1.2
[0.1.1]: https://github.com/themouette/vignoble/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/themouette/vignoble/releases/tag/v0.1.0
