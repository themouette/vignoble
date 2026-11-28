# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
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

[Unreleased]: https://github.com/themouette/vignoble/compare/v0.1.3...HEAD
[0.1.3]: https://github.com/themouette/vignoble/compare/v0.1.2...v0.1.3
[0.1.2]: https://github.com/themouette/vignoble/compare/v0.1.1...v0.1.2
[0.1.1]: https://github.com/themouette/vignoble/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/themouette/vignoble/releases/tag/v0.1.0
