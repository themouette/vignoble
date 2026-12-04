# Common Workflows & Patterns

This guide covers two composable workflow patterns that combine **`saisonnier`**, **`sarment`**, and **`cep`**:

1. [**Stacked Task Chains & In-Flight Splicing**](#1-stacked-task-chains--in-flight-splicing) — Enqueue a linear stack of dependent tasks with `--hold`, `--base <prev-branch>`, and `key:value` labels (`-l feature:<stack> -l step:<n>`), advance the chain automatically via `[saisonnier.hooks].on_completed` or manually via `saisonnier unhold --filter`, and splice new intermediate steps in-flight with `saisonnier edit`.
2. [**Workspace Preparation & Branch Hygiene in `[saisonnier.hooks].pre_run`**](#2-workspace-preparation--branch-hygiene-in-saisonnierhookspre_run) — Use `sarment clean prod -y` inside `pre_run` to fetch `origin` and prune merged local branches not checked out in any worktree, while keeping `HEAD`-mutating Git operations (`git rebase`, `git reset`, `git commit`) out of `pre_run` and inside the agent's task prompt.

---

## 1. Stacked Task Chains & In-Flight Splicing

When a feature is too large for a single pull request, you can decompose it into a **stacked chain of dependent branches** (`feat/auth-1` → `feat/auth-2` → `feat/auth-3`) and queue the entire stack up front with `saisonnier enqueue`.

- **Step 1** is enqueued ready so `saisonnier` claims a free `cep` immediately.
- **Downstream steps** (`step:2`, `step:3`, …) are enqueued with `--hold` (`-H`) and `--base <prev-branch>` so they wait in the queue until their parent branch is ready, then branch directly off the parent branch when unheld.
- **Labels** (`-l feature:<stack> -l step:<n>` and/or `-l depends-on:<prev-branch>`) group the stack in `saisonnier list` and `vignoble ui` and make targeting individual steps with `--filter` (`-f`) deterministic.

### Queueing a Stacked Chain

```bash
# Step 1 starts immediately on a free cep, branching from origin/main
saisonnier enqueue \
  -b feat/auth-1 \
  --base origin/main \
  -l feature:auth -l step:1 \
  "1. Add user session and refresh_tokens database schema and migrations"

# Step 2 starts on hold and will branch from feat/auth-1 when unheld
saisonnier enqueue --hold \
  -b feat/auth-2 \
  --base feat/auth-1 \
  -l feature:auth -l step:2 -l depends-on:feat/auth-1 \
  "2. Implement token rotation and revocation service on top of feat/auth-1"

# Step 3 starts on hold and will branch from feat/auth-2 when unheld
saisonnier enqueue --hold \
  -b feat/auth-3 \
  --base feat/auth-2 \
  -l feature:auth -l step:3 -l depends-on:feat/auth-2 \
  "3. Wire HTTP auth middleware and login/refresh endpoints"
```

Inspect the entire stack (or only held steps) at any time:

```bash
saisonnier -f feature:auth
saisonnier list -f feature:auth --held
```

### Advancing the Stack

You can unhold the next step either **manually** (after reviewing the parent run) or **automatically** via `[saisonnier.hooks].on_completed`.

#### Option A: Manual / Supervisor-Driven Unhold (`saisonnier unhold --filter`)

Wait for Step 1 to finish, review its commits or open a PR, and then unhold Step 2 by label filter:

```bash
# Wait for Step 1 to finish (or wake early if the worker is blocked on a question)
saisonnier wait -f feature:auth -f step:1

# Inspect the completed run receipt and summary
saisonnier inspect feat/auth-1

# Release Step 2 and immediately trigger `saisonnier tick`
saisonnier unhold --filter feature:auth --filter step:2
# (or: saisonnier unhold -f depends-on:feat/auth-1)
```

#### Option B: Automatic Advancement in `[saisonnier.hooks].on_completed`

Configure `on_completed` in `.vignoble.toml` or `~/.config/vignoble/config.toml` so `saisonnier` automatically unholds the task that depends on `$SAISONNIER_BRANCH` (or the next `step:<n+1>` in the same `feature:<stack>`) as soon as a run finishes cleanly (`status = "completed"`):

```toml
[saisonnier.hooks]
# Unhold any queued task waiting on the branch that just completed:
on_completed = 'saisonnier unhold --no-tick --filter "depends-on:$SAISONNIER_BRANCH" || true'
```

Or, if you prefer purely numeric `feature:<stack>` + `step:<n>` progression without `depends-on` labels, parse `$SAISONNIER_LABELS` (formatted as comma-separated `key:value` pairs such as `feature:auth,step:1`):

```toml
[saisonnier.hooks]
on_completed = '''
feature=$(printf '%s\n' "$SAISONNIER_LABELS" | tr ',' '\n' | sed -n 's/^feature://p' | head -n1)
step=$(printf '%s\n' "$SAISONNIER_LABELS" | tr ',' '\n' | sed -n 's/^step://p' | head -n1)
if [ -n "$feature" ] && [ -n "$step" ]; then
  next_step=$((step + 1))
  saisonnier unhold --no-tick --filter "feature:$feature" --filter "step:$next_step" || true
fi
'''
```

> **Why pass `--no-tick` inside `on_completed`?**
> `saisonnier` executes `on_completed` **before** unlocking the current run's `cep` worktree and automatically runs `saisonnier tick` right after hooks finish and the `cep` is released. Passing `--no-tick` marks the next step ready in the queue so the post-hook `tick` can immediately claim the newly freed `cep`.

### In-Flight Splicing with `saisonnier edit`

While Step 1 (`feat/auth-1`) is running—or after reviewing its output—you may discover that an extra intermediate step (`feat/auth-1b`) is needed before Step 2 (`feat/auth-2`) starts. Because Step 2 and Step 3 are still queued on hold, you can **splice** the new step into the middle of the chain in-flight using `saisonnier edit` without cancelling and re-enqueueing the rest of the stack:

```bash
# 1. Shift Step 3's step label from step:3 to step:4
saisonnier edit -f feature:auth -f step:3 \
  -l -step:3 -l +step:4

# 2. Retarget Step 2 (`feat/auth-2`) to branch off the new intermediate branch (`feat/auth-1b`)
#    and shift its step label from step:2 to step:3
saisonnier edit -f feature:auth -f step:2 \
  --base feat/auth-1b \
  -l -step:2 -l +step:3 \
  -l -depends-on:feat/auth-1 -l +depends-on:feat/auth-1b

# 3. Enqueue the new intermediate step (`feat/auth-1b`) at step:2 on top of `feat/auth-1`
#    (omit --hold if feat/auth-1 has already completed and you want feat/auth-1b to start now)
saisonnier enqueue --hold \
  -b feat/auth-1b \
  --base feat/auth-1 \
  -l feature:auth -l step:2 -l depends-on:feat/auth-1 \
  "1b. Extract token signature verifier before implementing rotation service"
```

You can also edit a held task interactively in `$EDITOR` (including its `title:`, `branch:`, `base:`, `hold:`, `labels:`, and prompt body) by passing its task ID or branch name:

```bash
saisonnier edit feat/auth-2
```

### Desktop Notifications on macOS (`osascript`) When a Stack Finishes

Because `saisonnier wait` accepts label filters (`-f`) and polls queued and held tasks until every matched task in the stack has been popped into a run and reached a terminal state (or wakes early if any worker becomes `{blocked}` `❓`), you can pair `saisonnier wait` with macOS `osascript` from your local terminal—even when the stack is running on a remote SSH parcelle (`-P <parcelle>`):

```bash
# Wait for all queued/held/running steps in feature:auth (locally or on a remote parcelle)
# and display a macOS notification when the stack finishes or needs attention:
saisonnier wait [-P <parcelle>] -f feature:auth \
  && osascript -e 'display notification "Stack feature:auth finished" with title "saisonnier"'
```

When running `saisonnier` locally on macOS, you can also trigger `osascript` directly inside `[saisonnier.hooks].on_completed` and `on_failed` (for example, notifying on any failure, or notifying when the final step in a `feature:<stack>` chain completes and no remaining tasks for that stack are left in the queue):

```toml
[saisonnier.hooks]
on_completed = '''
# 1. Unhold the next dependent step in the stack (if any)
saisonnier unhold --no-tick --filter "depends-on:$SAISONNIER_BRANCH" || true

# 2. On macOS, notify when a run (or the last queued step of a feature:<stack>) completes
if command -v osascript >/dev/null 2>&1; then
  feature=$(printf '%s\n' "$SAISONNIER_LABELS" | tr ',' '\n' | sed -n 's/^feature://p' | head -n1)
  if [ -n "$feature" ]; then
    remaining=$(saisonnier list --json -f "feature:$feature" | grep -c '"task_id"' || true)
    if [ "${remaining:-0}" -eq 0 ]; then
      osascript -e "display notification \"Stack feature:$feature finished ($SAISONNIER_BRANCH)\" with title \"saisonnier\"" || true
    fi
  else
    osascript -e "display notification \"Completed $SAISONNIER_BRANCH on $SAISONNIER_CEP\" with title \"saisonnier\"" || true
  fi
fi
'''

on_failed = '''
if command -v osascript >/dev/null 2>&1; then
  osascript -e "display notification \"Run $SAISONNIER_RUN_ID ($SAISONNIER_BRANCH) $SAISONNIER_STATUS\" with title \"saisonnier failed\"" || true
fi
'''
```

---

## 2. Workspace Preparation & Branch Hygiene in `[saisonnier.hooks].pre_run`

Long-living `cep` worktree pools accumulate merged local feature branches over time. `[saisonnier.hooks].pre_run` runs inside the claimed `cep` worktree (`$SAISONNIER_WORKTREE_PATH`) right before `saisonnier` spawns the coding agent. If `pre_run` exits with a non-zero status code, `saisonnier` aborts the run cleanly (`status = "failed"`) without invoking the agent.

### Safe Branch Hygiene & Workspace Setup with `sarment`

Use `pre_run` for non-destructive workspace preparation and branch hygiene—most notably running **`sarment clean prod -y`**:

- **`sarment clean prod -y`** fetches the latest refs from `origin` and deletes local branches that have already been merged into `prod` (automatically aliasing `prod` to `main` or `master` when no `prod` branch exists), while safely skipping any branch checked out in an active `cep` worktree.
- Pass `--squash` (`sarment clean prod --squash -y`) if your repository merges pull requests via squash-merge.
- When `saisonnier` claims a `cep` for a **brand-new** branch (`-b <new-branch>`), `saisonnier` creates the branch from `--base` (`$SAISONNIER_BASE`, defaulting to `[saisonnier].base` / `[cep].base_ref`).

```toml
[saisonnier]
base = "origin/main"

[saisonnier.hooks]
# Fetch origin and prune local branches already merged into prod/main
# (skips any branch checked out in a cep worktree; add --squash for squash-merged PRs)
pre_run = "sarment clean prod -y || true"
```

### ⚠️ Why You Must Not Mutate `HEAD` (`git rebase`, `git reset`, `git commit`) in `pre_run`

Do **not** run `git rebase`, `git reset`, or `git commit` inside `[saisonnier.hooks].pre_run`. Before `pre_run` executes, `saisonnier` has already:

1. Checked out `$SAISONNIER_BRANCH` in the `cep` worktree and recorded **`receipt.start_sha`** as the current `HEAD` commit.
2. Restored any uncommitted tracked, staged, and untracked changes from `refs/vignoble/paused/<run_id>` when resuming or continuing a `paused`, `dirty`, `failed`, or `crashed` run.

Mutating `HEAD` inside `pre_run` breaks the worker lifecycle in three ways:

- **Corrupted `start_sha..end_sha` diffs and `no_changes` detection:** Because `receipt.start_sha` is captured *before* `pre_run`, rewriting `HEAD` in `pre_run` causes `saisonnier` to misclassify a zero-commit agent run as `completed` (or skew the commit list and diff shown in `saisonnier inspect` and `vignoble ui`).
- **Failures on restored unstaged/staged changes:** When a paused or dirty continuation task is unheld, its uncommitted worktree snapshot is already applied before `pre_run` starts; running `git rebase` in `pre_run` fails immediately on the dirty working tree.
- **Wedged `cep` worktrees on rebase conflicts:** An unattended conflict during `pre_run` leaves the worktree in a mid-rebase state or fails the run before the coding agent can resolve the conflict.

### Handling Rebases on Existing Branches via the Task Prompt

When a task continues on an existing branch (or when an upstream branch in a stack was updated after a downstream branch was created) and needs to be rebased onto `$SAISONNIER_BASE`, instruct the **coding agent** in the task prompt (or via `saisonnier send`) so the rebase happens *after* `start_sha` is recorded and the agent can resolve any conflicts:

```bash
saisonnier send feat/auth-2 \
  "Rebase feat/auth-2 onto feat/auth-1, resolve any conflicts, and run cargo test."
```
