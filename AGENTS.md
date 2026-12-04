# Repository Instructions for Coding Agents

## Documentation, Help Text, and Changelog Synchronization

When you add, change, or remove a CLI tool, subcommand, flag, environment variable, or configuration key, update all matching locations in the same change:

1. **CLI Help and Shell Integration:**
   - Update `clap` doc comments, `after_help`, and `grouped_commands_help()` in `crates/{vignoble,sarment,cep,saisonnier}/src/{main,lib}.rs`.
   - Update `render_shell_init`, `SUITE_SUBTOOLS`, and `install.sh` when you add or change shell wrappers, completions, or suite binaries.
2. **Embedded Agent Skill (`SKILL.md`):**
   - Update `render_skill_md` in `crates/vignoble/src/plugin.rs`.
   - Keep `vignoble plugin install` and `vignoble plugin upgrade` output accurate for all built-in agents.
3. **User and Developer Documentation:**
   - Update the root `README.md` and the affected crate README (`crates/{sarment,cep,saisonnier}/README.md`).
   - Update `docs/config.md` when TOML configuration keys, defaults, or environment variables change.
   - Update `docs/development.md` when architecture, build steps, or developer workflows change.
4. **Changelog:**
   - Add an entry under `## [Unreleased]` (`### Added`, `### Changed`, `### Fixed`, or `### Removed`) in `CHANGELOG.md`.
   - Prefix each bullet with the affected tool name (for example, ``- `saisonnier`: ...`` or ``- `vignoble` / `cep`: ...``).
   - Documentation-only PRs should not update `CHANGELOG.md`.
5. **Web UI Assets (`vignoble ui`):**
   - `crates/vignoble/src/ui.rs` embeds `crates/vignoble/ui/dist/{index.html,app.css,app.js}` at compile time with `include_str!`.
   - When you change files under `crates/vignoble/ui/src/` or `crates/vignoble/ui/index.html`, rebuild `crates/vignoble/ui/dist/` before you run `cargo test` or commit.

## Required Validation Before Finishing

Run these commands and fix all errors or warnings before you finish:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## Managed `saisonnier` Worktrees

- When the environment sets `VIGNOBLE_SAISONNIER=1`, do not run `cep claim`, `cep detach`, `cep release`, or `cep main --enable|--disable`.
- `saisonnier` owns the worktree lock and branch lifecycle for the active run.
