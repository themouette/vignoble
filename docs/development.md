# Development & Release Guide

## Workspace Architecture

`vignoble` is a Cargo workspace hosting a single multicall binary (`crates/vignoble`) that dispatches to the suite tools via `argv[0]` (or subcommand fallback):

- **`crates/cli-core`**: Shared CLI foundation (cascading TOML configuration, GitHub release self-update, terminal UI, version helpers).
- **`crates/git-core`**: Shared raw-`git` runner, porcelain worktree parser, batched ref/upstream sync inspector, squash-merge detector, and waterfall stage resolver.
- **`crates/sarment`**: Library crate implementing the `sarment` CLI (`all`, `list`, `clean`, `remove`).
- **`crates/cep`**: Library crate implementing the `cep` worktree pool CLI (`list`, `create`, `cd`, `detach`, `claim`, `release`, `remove`) with cross-parcelle (`-P / --parcelle` and `<parcelle>[:<cep>]`) support.
- **`crates/saisonnier`**: Library crate implementing the `saisonnier` autonomous worker CLI (`list`, `run`, `enqueue`, `edit`, `hold`, `unhold`, `label`, `cancel`, `clean`, `logs`, `inspect`, `resume`, `detach`, `send`, `wait`, `tick`).
- **`crates/vignoble`**: The single compiled binary (`vignoble`) handling `argv[0]` multicall dispatch, parcelle management (`list`, `plant`, `uproot`, `visit`), `ui`, `update`, `postinstall`, `shell-init`, `plugin`, and `agent-state`.

---

## Side-by-Side Release, `-dev`, and `-debug` Binaries

You can keep the production release (`vignoble`, `cep`, `sarment`, `saisonnier`), a local optimized build (`vignoble-dev`, `cep-dev`, `sarment-dev`, `saisonnier-dev`), and a local debug build (`vignoble-debug`, `cep-debug`, `sarment-debug`, `saisonnier-debug`) installed side-by-side in `~/.local/bin`.

`vignoble postinstall` automatically detects how it was built from its executable path (`std::env::current_exe()`), with **no flags required**:

| Executable Path (`current_exe()`) | Detected Target | Target Directory | Links Created |
| :--- | :--- | :--- | :--- |
| `.../target/release/vignoble` | Local release (`-dev`) | `~/.local/bin` | `vignoble-dev -> .../target/release/vignoble`<br>`cep-dev -> vignoble-dev`<br>`sarment-dev -> vignoble-dev`<br>`saisonnier-dev -> vignoble-dev` |
| `.../target/debug/vignoble` | Local debug (`-debug`) | `~/.local/bin` | `vignoble-debug -> .../target/debug/vignoble`<br>`cep-debug -> vignoble-debug`<br>`sarment-debug -> vignoble-debug`<br>`saisonnier-debug -> vignoble-debug` |
| `~/.local/bin/vignoble` *(or any other directory)* | Installed release (no suffix) | Same directory as `vignoble` | `cep -> vignoble`<br>`sarment -> vignoble`<br>`saisonnier -> vignoble` |

Across all three build flavors (`Release`, `-dev`, and `-debug`), `vignoble postinstall` also backfills missing `repo` keys in `~/.config/vignoble/parcelles.toml` by probing local `origin` remotes and running at most one non-interactive, parallel 5-second SSH probe per remote parcelle missing `repo`. Unreachable hosts and timeouts never fail `postinstall` and are reported on a single summary line for retry on the next run (while agent plugin upgrades via `vignoble plugin upgrade` remain release-only).

### Setting Up Local `-dev` and `-debug` Links

1. **Link the `-debug` suite (`vignoble-debug`, `cep-debug`, `sarment-debug`, `saisonnier-debug`):**
   ```bash
   cargo run --bin vignoble -- postinstall
   ```
2. **Link the `-dev` suite (`vignoble-dev`, `cep-dev`, `sarment-dev`, `saisonnier-dev`):**
   ```bash
   cargo build --release
   ./target/release/vignoble postinstall
   ```

Because `~/.local/bin/vignoble-dev` and `~/.local/bin/vignoble-debug` are symlinks pointing directly to `target/release/vignoble` and `target/debug/vignoble`:
- Every subsequent `cargo build` immediately updates `vignoble-debug`, `cep-debug`, `sarment-debug`, and `saisonnier-debug`.
- Every subsequent `cargo build --release` immediately updates `vignoble-dev`, `cep-dev`, `sarment-dev`, and `saisonnier-dev`.
- Your production `~/.local/bin/vignoble`, `cep`, `sarment`, and `saisonnier` remain untouched.

### How `argv[0]` Dispatch & Shell Integration Work With Suffixes

- **`argv[0]` Dispatch:** `invoked_tool_name()` strips `-dev` and `-debug` suffixes from `argv[0]`, so invoking `cep-dev` or `cep-debug` dispatches to `cep`, `sarment-dev` or `sarment-debug` dispatches to `sarment`, and `saisonnier-dev` or `saisonnier-debug` dispatches to `saisonnier`.
- **Shell Integration (`cep cd` / `cep claim` & `vignoble visit`):** `eval "$(vignoble shell-init --with-completion)"` defines wrapper functions for `cep`, `cep-dev`, `cep-debug`, `vignoble`, `vignoble-dev`, and `vignoble-debug` so `cep-dev cd <target>` and `vignoble-dev visit <target>` change directories or open remote SSH + `tmux` sessions in your active shell, and registers tab completions for the release, `-dev`, and `-debug` binaries across `vignoble`, `sarment`, `cep`, and `saisonnier`.

---

## Running Tests & Quality Checks

```bash
# Format all crates
cargo fmt --all

# Run clippy across all workspace targets
cargo clippy --workspace --all-targets --all-features -- -D warnings

# Run unit and integration tests
cargo test --workspace
```

---

## Creating a Release (`./bin/release`)

Releases are driven by annotated Git tags (`vMAJOR.MINOR.PATCH`) using `./bin/release`:

```bash
./bin/release patch   # 0.1.0 -> 0.1.1
./bin/release minor   # 0.1.0 -> 0.2.0
./bin/release major   # 0.1.0 -> 1.0.0
./bin/release 0.2.0   # Explicit version
```

What `./bin/release` does:
1. Verifies `Cargo.toml`, `Cargo.lock`, and `CHANGELOG.md` have no uncommitted changes.
2. Checks that you are on the `main` branch and that tag `v<VERSION>` does not already exist.
3. Runs `cargo test --workspace` and `cargo clippy --workspace --all-targets --all-features -- -D warnings`.
4. Updates `[workspace.package] version` in `Cargo.toml` and `Cargo.lock`, and updates `CHANGELOG.md`.
5. Creates a signed commit (`Release version <VERSION>`) and annotated tag (`v<VERSION>`).
6. Prompts to push `HEAD` and `v<VERSION>` to `origin`, triggering `.github/workflows/release.yml` to build and publish `vignoble-<platform>.tar.gz` assets.
