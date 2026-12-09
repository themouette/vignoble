use crate::{
    commands::{
        is_same_session_continuation, reconcile_running_receipts, resolve_filtered_targets,
        resolve_same_session_parent, tick, ExecutionContext, TargetScope,
    },
    config::EffectiveConfig,
    parcelle,
    store::{
        first_line_preview, format_duration, format_labels_display, matches_label_filters,
        now_unix_secs, parse_label_filters, short_sha, LabelFilter, Labels, QueuedTask, RunReceipt,
        RunStatus,
    },
    tmux,
};
use anyhow::Result;
use clap::{Args, ValueEnum};
use cli_core::ui::{
    color_str, middle_ellipsis_preview, sanitize_single_line_preview, AgentMarker,
    AGENT_BLOCKED_SYMBOL, AGENT_WAITING_SYMBOL, AGENT_WARNING_SYMBOL, AGENT_WORKING_SYMBOL,
    RUN_UNREAD_SYMBOL,
};
use git_core::worktree::{list_agent_markers, list_worktrees};
use serde::Serialize;
use std::io::IsTerminal;

pub const SHORT_PREVIEW_MAX_WIDTH: usize = 44;

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
#[clap(rename_all = "snake_case")]
pub enum StatusFilter {
    Running,
    Working,
    Blocked,
    Waiting,
    Paused,
    Completed,
    #[value(name = "no_changes", alias = "no-changes")]
    NoChanges,
    Dirty,
    Failed,
    Crashed,
    #[value(name = "cancelled", alias = "canceled")]
    Cancelled,
    Queued,
    Ready,
    #[value(name = "held", alias = "hold")]
    Held,
    #[value(name = "needs_fix", aliases = ["needs-fix", "error"])]
    NeedsFix,
}

impl StatusFilter {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Working => "working",
            Self::Blocked => "blocked",
            Self::Waiting => "waiting",
            Self::Paused => "paused",
            Self::Completed => "completed",
            Self::NoChanges => "no_changes",
            Self::Dirty => "dirty",
            Self::Failed => "failed",
            Self::Crashed => "crashed",
            Self::Cancelled => "cancelled",
            Self::Queued => "queued",
            Self::Ready => "ready",
            Self::Held => "held",
            Self::NeedsFix => "needs_fix",
        }
    }

    /// Return true when an active run (`RunStatus::Running`) with `marker` matches this filter.
    pub fn matches_active(self, marker: Option<&str>) -> bool {
        let parsed = resolve_active_marker(marker);
        match self {
            Self::Running => true,
            Self::Working => parsed == AgentMarker::Working,
            Self::Blocked => parsed == AgentMarker::Blocked,
            Self::Waiting => parsed == AgentMarker::Waiting,
            _ => false,
        }
    }

    /// Return true when a stopped run (`status != RunStatus::Running`) matches this filter.
    pub fn matches_stopped(self, status: RunStatus) -> bool {
        matches!(
            (self, status),
            (Self::Paused | Self::Held, RunStatus::Paused)
                | (Self::Completed, RunStatus::Completed)
                | (Self::NoChanges, RunStatus::NoChanges)
                | (Self::Dirty, RunStatus::Dirty)
                | (Self::Failed, RunStatus::Failed)
                | (Self::Crashed, RunStatus::Crashed)
                | (Self::Cancelled, RunStatus::Cancelled)
        )
    }

    /// Return true when a queued task with `hold` and `last_error` matches this filter.
    pub fn matches_queued_state(self, hold: bool, last_error: Option<&str>) -> bool {
        let has_error = last_error.map(str::trim).is_some_and(|s| !s.is_empty());
        match self {
            Self::Queued => true,
            Self::Ready => !hold,
            Self::Held => hold,
            Self::NeedsFix => has_error,
            _ => false,
        }
    }

    /// Return true when `task` matches this filter.
    pub fn matches_queued(self, task: &QueuedTask) -> bool {
        self.matches_queued_state(task.hold, task.last_error.as_deref())
    }
}

pub fn resolve_active_marker(marker: Option<&str>) -> AgentMarker {
    match marker.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => AgentMarker::from_raw(raw),
        None => AgentMarker::Working,
    }
}

/// Return true when an active run (`RunStatus::Running`) requires user attention.
pub fn active_needs_attention(marker: Option<&str>) -> bool {
    resolve_active_marker(marker) != AgentMarker::Working
}

/// Return true when a stopped run (`status != RunStatus::Running`) is unread or requires action.
pub fn stopped_needs_attention(status: RunStatus, seen: bool) -> bool {
    if status == RunStatus::Running {
        return false;
    }
    !seen
        || matches!(
            status,
            RunStatus::Failed
                | RunStatus::Crashed
                | RunStatus::Dirty
                | RunStatus::Paused
                | RunStatus::NoChanges
        )
}

/// Return true when a queued task has a launch error or is ready and blocked by a branch collision.
pub fn queued_needs_attention(
    hold: bool,
    last_error: Option<&str>,
    blocked_reason: Option<&str>,
) -> bool {
    let has_error = last_error.map(str::trim).is_some_and(|s| !s.is_empty());
    let is_blocked_ready = !hold && blocked_reason.map(str::trim).is_some_and(|s| !s.is_empty());
    has_error || is_blocked_ready
}

/// Resolve a sanitized single-line preview source from `title` or the first non-empty line of `prompt`.
pub fn resolve_task_preview_source(title: Option<&str>, prompt: &str) -> String {
    title
        .into_iter()
        .chain(prompt.lines())
        .map(sanitize_single_line_preview)
        .find(|s| !s.is_empty())
        .unwrap_or_default()
}

/// Format the branch column for a queued task in `--short` mode, falling back to `(auto #<last-4>)`.
pub fn format_short_task_branch(branch: Option<&str>, task_id: &str) -> String {
    if let Some(b) = branch
        .map(sanitize_single_line_preview)
        .filter(|s| !s.is_empty())
    {
        return b;
    }
    let clean_id = sanitize_single_line_preview(task_id);
    let n = clean_id.chars().count();
    let suffix: String = clean_id.chars().skip(n.saturating_sub(4)).collect();
    if suffix.is_empty() {
        "(auto)".to_string()
    } else {
        format!("(auto #{suffix})")
    }
}

/// Build the remote `saisonnier list` argument vector and determine whether to allocate an SSH TTY.
pub fn build_forwarded_list_args(args: &ListArgs, stdout_is_tty: bool) -> (Vec<String>, bool) {
    let mut out = vec!["list".to_string()];
    for (cond, flag) in [
        (args.json, "--json"),
        (args.watch, "--watch"),
        (args.attention, "--attention"),
        (args.unread, "--unread"),
        (args.short, "--short"),
        (args.held, "--held"),
        (args.ready, "--ready"),
    ] {
        if cond {
            out.push(flag.to_string());
        }
    }
    if let Some(secs) = args.watch_interval {
        out.extend(["--watch-interval".to_string(), secs.to_string()]);
    }
    if !args.status.is_empty() {
        let joined = args
            .status
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join(",");
        out.extend(["--status".to_string(), joined]);
    }
    if args.all {
        out.push("--all".to_string());
    } else {
        out.extend(["--limit".to_string(), args.limit.to_string()]);
    }
    for f in &args.filter {
        out.extend(["--filter".to_string(), f.clone()]);
    }
    (out, args.is_watching() && stdout_is_tty)
}

fn format_watch_command_label(args: &ListArgs) -> String {
    let (forwarded, _) = build_forwarded_list_args(args, false);
    format!("saisonnier {}", forwarded.join(" "))
}

/// Shared list/status flags flattened into top-level `Cli`.
#[derive(Args, Debug, Clone, Default)]
pub struct TopLevelListFlags {
    /// Continuously refresh the list output in-place until Ctrl+C
    #[arg(short = 'w', long = "watch")]
    pub watch: bool,
    /// Refresh interval in seconds for --watch (default: 10, implies --watch)
    #[arg(long, value_name = "SECS", value_parser = clap::value_parser!(u64).range(1..))]
    pub watch_interval: Option<u64>,
    /// Filter displayed items by status (comma-separated or repeated)
    #[arg(long, value_name = "STATUS", value_delimiter = ',', ignore_case = true)]
    pub status: Vec<StatusFilter>,
    /// Show only items that need user attention or action
    #[arg(long = "attention", visible_alias = "needs-attention")]
    pub attention: bool,
    /// Show only finished runs marked unread
    #[arg(short = 'u', long = "unread")]
    pub unread: bool,
    /// Compact summary view
    #[arg(short = 's', long = "short")]
    pub short: bool,
}

impl TopLevelListFlags {
    pub fn first_used_flag(&self) -> Option<&'static str> {
        [
            (self.watch, "--watch"),
            (self.watch_interval.is_some(), "--watch-interval"),
            (!self.status.is_empty(), "--status"),
            (self.attention, "--attention"),
            (self.unread, "--unread"),
            (self.short, "--short"),
        ]
        .into_iter()
        .find_map(|(used, name)| used.then_some(name))
    }

    pub fn is_watching(&self) -> bool {
        self.watch || self.watch_interval.is_some()
    }

    pub fn effective_watch_interval_secs(&self) -> u64 {
        self.watch_interval.unwrap_or(10).max(1)
    }

    pub fn has_status_or_attention_filters(&self) -> bool {
        !self.status.is_empty() || self.attention || self.unread
    }

    pub fn merge_from(&mut self, mut top: Self) {
        self.watch |= top.watch;
        if self.watch_interval.is_none() {
            self.watch_interval = top.watch_interval;
        }
        if !top.status.is_empty() {
            top.status.append(&mut self.status);
            self.status = top.status;
        }
        self.attention |= top.attention;
        self.unread |= top.unread;
        self.short |= top.short;
    }

    pub fn validate_with_json(&self, json: bool) -> Result<()> {
        for (cond, flag) in [
            (self.watch, "--watch"),
            (self.watch_interval.is_some(), "--watch-interval"),
            (self.short, "--short"),
        ] {
            if json && cond {
                anyhow::bail!("'{flag}' cannot be used with '--json'");
            }
        }
        Ok(())
    }

    pub fn matches_active(
        &self,
        marker: Option<&str>,
        labels: &Labels,
        lf: &[LabelFilter],
    ) -> bool {
        !self.unread
            && (lf.is_empty() || matches_label_filters(labels, lf))
            && (!self.attention || active_needs_attention(marker))
            && (self.status.is_empty() || self.status.iter().any(|f| f.matches_active(marker)))
    }

    pub fn matches_stopped(
        &self,
        status: RunStatus,
        seen: bool,
        labels: &Labels,
        lf: &[LabelFilter],
    ) -> bool {
        (!self.unread || !seen)
            && (lf.is_empty() || matches_label_filters(labels, lf))
            && (!self.attention || stopped_needs_attention(status, seen))
            && (self.status.is_empty() || self.status.iter().any(|f| f.matches_stopped(status)))
    }

    pub fn matches_task(
        &self,
        hold: bool,
        last_error: Option<&str>,
        blocked: Option<&str>,
        labels: &Labels,
        lf: &[LabelFilter],
    ) -> bool {
        !self.unread
            && (lf.is_empty() || matches_label_filters(labels, lf))
            && (!self.attention || queued_needs_attention(hold, last_error, blocked))
            && (self.status.is_empty()
                || self
                    .status
                    .iter()
                    .any(|f| f.matches_queued_state(hold, last_error)))
    }
}

#[derive(Args, Debug, Clone)]
pub struct ListArgs {
    /// Output machine-readable JSON
    #[arg(long = "json", conflicts_with_all = ["watch", "watch_interval", "short"])]
    pub json: bool,

    #[command(flatten)]
    pub flags: TopLevelListFlags,

    /// Maximum number of recent runs to display
    #[arg(short = 'n', long = "limit", default_value_t = 20)]
    pub limit: usize,

    /// Show all recent runs (ignores --limit)
    #[arg(short = 'a', long = "all")]
    pub all: bool,

    /// Filter tasks and runs by label (e.g. key:value, key:v1,v2, key, -key, -key:v1,v2)
    #[arg(
        short = 'f',
        long = "filter",
        value_name = "FILTER",
        allow_hyphen_values = true
    )]
    pub filter: Vec<String>,

    /// Show only queued tasks that are currently on hold
    #[arg(long = "held", conflicts_with_all = ["ready", "status", "attention", "unread"])]
    pub held: bool,

    /// Show only queued tasks that are ready to run (not on hold)
    #[arg(long = "ready", conflicts_with_all = ["held", "status", "attention", "unread"])]
    pub ready: bool,

    /// Target local or remote parcelle configured in parcelles.toml or [parcelle.<name>]
    #[arg(short = 'P', long = "parcelle")]
    pub parcelle: Option<String>,
}

impl Default for ListArgs {
    fn default() -> Self {
        Self {
            json: false,
            flags: TopLevelListFlags::default(),
            limit: 20,
            all: false,
            filter: Vec::new(),
            held: false,
            ready: false,
            parcelle: None,
        }
    }
}

impl std::ops::Deref for ListArgs {
    type Target = TopLevelListFlags;
    fn deref(&self) -> &Self::Target {
        &self.flags
    }
}

impl std::ops::DerefMut for ListArgs {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.flags
    }
}

impl ListArgs {
    pub fn merge_top_level(&mut self, top: TopLevelListFlags) {
        self.flags.merge_from(top);
    }

    pub fn validate(&self) -> Result<()> {
        self.flags.validate_with_json(self.json)?;
        if self.held && self.ready {
            anyhow::bail!("'--held' cannot be used with '--ready'");
        }
        if (self.held || self.ready) && self.has_status_or_attention_filters() {
            let legacy_flag = if self.held { "--held" } else { "--ready" };
            let conflicting = if !self.status.is_empty() {
                "--status"
            } else if self.attention {
                "--attention"
            } else {
                "--unread"
            };
            anyhow::bail!("'{legacy_flag}' cannot be used with '{conflicting}'");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ActiveRunView {
    #[serde(flatten)]
    pub receipt: RunReceipt,
    pub marker: Option<String>,
    pub elapsed_secs: Option<u64>,
    pub attached: bool,
    pub pending_tasks: Vec<QueuedTask>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RecentRunView {
    #[serde(flatten)]
    pub receipt: RunReceipt,
    pub pending_tasks: Vec<QueuedTask>,
}

#[derive(Debug, Serialize)]
pub struct StatusReport {
    pub queued: Vec<QueuedTask>,
    pub active: Vec<ActiveRunView>,
    pub recent: Vec<RecentRunView>,
}

pub fn execute(ctx: &ExecutionContext, args: &ListArgs) -> Result<()> {
    args.validate()?;
    let label_filters = parse_label_filters(&args.filter)?;

    if let Some(ref parcelle_name) = args.parcelle {
        let (forwarded, allocate_tty) =
            build_forwarded_list_args(args, std::io::stdout().is_terminal());
        return parcelle::relay_command(&ctx.config, parcelle_name, &forwarded, None, allocate_tty);
    }

    if args.json {
        let snapshot = collect_list_snapshot(ctx, args, &label_filters)?;
        let report = StatusReport {
            queued: snapshot.filtered.queued_for_json,
            active: snapshot.filtered.active,
            recent: snapshot.filtered.recent,
        };
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    if args.is_watching() {
        let interval_secs = args.effective_watch_interval_secs();
        let command_label = format_watch_command_label(args);
        cli_core::ui::run_watch_loop(interval_secs, &command_label, || {
            render_list_frame(ctx, args, &label_filters)
        })?;
        return Ok(());
    }

    let frame = render_list_frame(ctx, args, &label_filters)?;
    print!("{frame}");
    if !frame.is_empty() && !frame.ends_with('\n') {
        println!();
    }
    Ok(())
}

struct ListSnapshot {
    filtered: FilteredListViews,
    blocked_reasons: std::collections::HashMap<String, String>,
    pool_unavailability: Option<String>,
    now: u64,
}

fn collect_list_snapshot(
    ctx: &ExecutionContext,
    args: &ListArgs,
    label_filters: &[LabelFilter],
) -> Result<ListSnapshot> {
    {
        let _lock = ctx.store.acquire_tick_lock()?;
        reconcile_running_receipts(ctx)?;
    }

    let resolved = resolve_filtered_targets(
        ctx,
        TargetScope::List {
            held_only: args.held,
            ready_only: args.ready,
        },
        &[],
        &[],
    )?;
    let queued: Vec<QueuedTask> = resolved
        .tasks
        .into_iter()
        .filter(|t| label_filters.is_empty() || matches_label_filters(&t.labels, label_filters))
        .collect();
    let receipts = resolved.runs;
    let markers = list_agent_markers(&ctx.git);
    let session_attachments = if receipts
        .iter()
        .any(|r| r.status == RunStatus::Running && !r.tmux_session.is_empty())
    {
        tmux::list_session_attachments()
    } else {
        std::collections::HashMap::new()
    };
    let now = now_unix_secs();

    let mut active = Vec::new();
    let mut recent = Vec::new();
    for mut receipt in receipts {
        receipt.ensure_initial_turn_recorded();
        let pending_tasks: Vec<QueuedTask> = queued
            .iter()
            .filter(|task| is_same_session_continuation(task, &receipt))
            .cloned()
            .collect();
        if receipt.status == RunStatus::Running {
            let marker = markers.get(&receipt.cep).cloned();
            let elapsed_secs = receipt.elapsed_secs(now);
            let attached = !receipt.tmux_session.is_empty()
                && session_attachments
                    .get(&receipt.tmux_session)
                    .copied()
                    .unwrap_or(false);
            active.push(ActiveRunView {
                receipt,
                marker,
                elapsed_secs,
                attached,
                pending_tasks,
            });
        } else {
            recent.push(RecentRunView {
                receipt,
                pending_tasks,
            });
        }
    }

    let worktrees = if queued.is_empty() {
        Vec::new()
    } else {
        list_worktrees(&ctx.git).unwrap_or_default()
    };
    let active_followup_ids: std::collections::HashSet<String> = active
        .iter()
        .flat_map(|item| item.pending_tasks.iter().map(|t| t.task_id.clone()))
        .collect();
    let blocked_reasons: std::collections::HashMap<String, String> = queued
        .iter()
        .filter(|task| !active_followup_ids.contains(&task.task_id))
        .filter_map(|task| {
            tick::describe_task_branch_collision(ctx, task, &worktrees)
                .map(|reason| (task.task_id.clone(), reason))
        })
        .collect();

    let pool_unavailability = if queued.iter().any(|t| !t.hold) {
        git_core::worktree::describe_pool_unavailability(&ctx.git, &worktrees)
    } else {
        None
    };

    let filtered = filter_and_limit_list_views_with_labels(
        queued,
        active,
        recent,
        args,
        &blocked_reasons,
        label_filters,
    );
    Ok(ListSnapshot {
        filtered,
        blocked_reasons,
        pool_unavailability,
        now,
    })
}

fn render_list_frame(
    ctx: &ExecutionContext,
    args: &ListArgs,
    label_filters: &[LabelFilter],
) -> Result<String> {
    let mut snapshot = collect_list_snapshot(ctx, args, label_filters)?;
    sort_active_runs_by_attention(&mut snapshot.filtered.active);
    if args.short {
        Ok(render_short_output(
            &ctx.repo_name,
            &snapshot.filtered.active,
            &snapshot.filtered.standalone_queued,
            &snapshot.filtered.recent,
            &ctx.config,
            &snapshot.blocked_reasons,
            snapshot.now,
        ))
    } else {
        Ok(render_standard_output(
            &snapshot.filtered.active,
            &snapshot.filtered.standalone_queued,
            &snapshot.filtered.recent,
            &ctx.config,
            &snapshot.blocked_reasons,
            snapshot.pool_unavailability.as_deref(),
            snapshot.now,
        ))
    }
}

fn render_standard_output(
    active: &[ActiveRunView],
    standalone_queued: &[QueuedTask],
    recent: &[RecentRunView],
    config: &EffectiveConfig,
    blocked_reasons: &std::collections::HashMap<String, String>,
    pool_unavailability: Option<&str>,
    now: u64,
) -> String {
    if standalone_queued.is_empty() && active.is_empty() && recent.is_empty() {
        return "No queued tasks, active saisonniers, or past runs.\n".to_string();
    }
    let mut sections = Vec::new();
    if !active.is_empty() {
        let mut s = format!("{}\n", color_str("Active saisonniers:", "bold"));
        for item in active {
            s.push_str(&format_active_run_lines(item));
            s.push('\n');
        }
        sections.push(s);
    }
    if !standalone_queued.is_empty() {
        let mut s = format!("{}\n", color_str("Queued tasks:", "bold"));
        for task in standalone_queued {
            let blocked = blocked_reasons.get(&task.task_id).map(String::as_str);
            s.push_str(&format_queued_task_line_with_blocked(task, config, blocked));
            s.push('\n');
        }
        if let Some(reason) = pool_unavailability.map(str::trim).filter(|r| {
            !r.is_empty()
                && standalone_queued.iter().any(|t| {
                    !t.hold
                        && t.last_error
                            .as_deref()
                            .map(str::trim)
                            .unwrap_or("")
                            .is_empty()
                        && !blocked_reasons.contains_key(&t.task_id)
                })
        }) {
            s.push_str(&format!(
                "  {}\n",
                color_str(
                    &format!(
                        "↳ pool unavailable: {}",
                        sanitize_single_line_preview(reason)
                    ),
                    "grey"
                )
            ));
        }
        sections.push(s);
    }
    if !recent.is_empty() {
        let mut s = format!("{}\n", color_str("Recent runs:", "bold"));
        for item in recent {
            s.push_str(&format_recent_run_lines_with_blocked(
                item,
                now,
                blocked_reasons,
            ));
            s.push('\n');
        }
        sections.push(s);
    }
    sections.join("\n")
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ShortSummaryCounts {
    pub blocked: usize,
    pub waiting: usize,
    pub working: usize,
    pub warning: usize,
    pub queued: usize,
    pub held: usize,
    pub unread: usize,
    pub failed: usize,
}

impl ShortSummaryCounts {
    pub fn record_active(&mut self, marker: Option<&str>) {
        match resolve_active_marker(marker) {
            AgentMarker::Blocked => self.blocked += 1,
            AgentMarker::Waiting => self.waiting += 1,
            AgentMarker::Working => self.working += 1,
            AgentMarker::Warning | AgentMarker::Custom(_) => self.warning += 1,
        }
    }

    pub fn record_followup(&mut self, hold: bool, err: Option<&str>, blocked: Option<&str>) {
        if queued_needs_attention(hold, err, blocked) {
            self.warning += 1;
        }
    }

    pub fn record_queued(&mut self, hold: bool, err: Option<&str>, blocked: Option<&str>) {
        if queued_needs_attention(hold, err, blocked) {
            self.warning += 1;
        } else if hold {
            self.held += 1;
        } else {
            self.queued += 1;
        }
    }

    pub fn record_recent(&mut self, status: RunStatus, seen: bool) {
        if !seen {
            self.unread += 1;
        }
        match status {
            RunStatus::Dirty | RunStatus::Crashed => self.warning += 1,
            RunStatus::Paused => self.held += 1,
            RunStatus::Failed => self.failed += 1,
            _ => {}
        }
    }

    pub fn format_summary(&self) -> String {
        let mut parts = Vec::new();
        for (count, sym) in [
            (self.blocked, AGENT_BLOCKED_SYMBOL.to_string()),
            (self.waiting, AGENT_WAITING_SYMBOL.to_string()),
            (self.working, AGENT_WORKING_SYMBOL.to_string()),
            (self.warning, color_str(AGENT_WARNING_SYMBOL, "orange")),
            (self.queued, "•".to_string()),
            (self.held, color_str("⏸", "yellow")),
            (self.unread, RUN_UNREAD_SYMBOL.to_string()),
            (self.failed, color_str("✖", "red")),
        ] {
            if count > 0 {
                parts.push(format!("{sym} {count}"));
            }
        }
        if parts.is_empty() {
            color_str("idle", "grey")
        } else {
            parts.join("  ")
        }
    }
}

fn non_empty_or_dash(raw: &str) -> String {
    let clean = sanitize_single_line_preview(raw);
    if clean.is_empty() {
        "-".to_string()
    } else {
        clean
    }
}

fn short_queued_badge(
    hold: bool,
    has_err: bool,
    has_blk: bool,
) -> (&'static str, &'static str, Option<&'static str>) {
    if has_err {
        (AGENT_WARNING_SYMBOL, "needs fix", Some("orange"))
    } else if has_blk {
        (AGENT_WARNING_SYMBOL, "blocked", Some("orange"))
    } else if hold {
        ("⏸", "held", Some("yellow"))
    } else {
        ("•", "queued", None)
    }
}

fn standard_queued_badge(hold: bool, has_err: bool) -> String {
    if has_err {
        color_str("⚠ [needs fix]", "orange")
    } else if hold {
        color_str("⏸", "yellow")
    } else {
        "•".to_string()
    }
}

fn sanitize_task_errors(
    hold: bool,
    last_error: Option<&str>,
    blocked_reason: Option<&str>,
) -> (Option<String>, Option<String>) {
    let err = last_error
        .map(sanitize_single_line_preview)
        .filter(|s| !s.is_empty());
    let blocked = if hold {
        None
    } else {
        blocked_reason
            .map(sanitize_single_line_preview)
            .filter(|s| !s.is_empty())
    };
    (err, blocked)
}

fn format_task_error_subline(
    indent: &str,
    last_error: Option<&str>,
    blocked: Option<&str>,
) -> Option<String> {
    if let Some(err) = last_error {
        Some(format!("{indent}{}", color_str(&format!("↳ {err}"), "red")))
    } else {
        blocked.map(|r| {
            format!(
                "{indent}{}",
                color_str(&format!("↳ waiting: {r}"), "orange")
            )
        })
    }
}

fn short_cell(plain: &str, color: Option<&str>) -> (usize, String) {
    let w = console::measure_text_width(plain);
    let c = match color {
        Some(col) if !plain.is_empty() => color_str(plain, col),
        _ => plain.to_string(),
    };
    (w, c)
}

fn short_precolored(plain: &str, colored: String) -> (usize, String) {
    (console::measure_text_width(plain), colored)
}

pub struct ShortRow {
    cols: [(usize, String); 7],
    pub sub_rows: Vec<String>,
}

impl ShortRow {
    pub fn for_active(
        marker: Option<&str>,
        (cep, branch): (&str, &str),
        (profile, model): (&str, Option<&str>),
        (preview, elapsed, attached): (Option<&str>, &str, bool),
        sub_rows: Vec<String>,
    ) -> Self {
        let m = marker
            .map(sanitize_single_line_preview)
            .filter(|s| !s.is_empty());
        let icon_str = m.as_deref().unwrap_or(AGENT_WORKING_SYMBOL);
        let prev = preview
            .filter(|p| !p.is_empty())
            .map(|p| format!("\"{p}\""))
            .unwrap_or_default();
        let el = non_empty_or_dash(elapsed);
        let tail = if attached {
            short_precolored(
                &format!("👀 {el}"),
                format!("{} {}", color_str("👀", "cyan"), color_str(&el, "grey")),
            )
        } else {
            short_cell(&el, Some("grey"))
        };
        Self {
            cols: [
                short_cell(icon_str, None),
                short_cell(&sanitize_single_line_preview(cep), Some("green")),
                short_cell(&sanitize_single_line_preview(branch), None),
                short_cell("running", Some(RunStatus::Running.color())),
                short_cell(&format!("[{}]", format_profile_label(profile, model)), None),
                short_cell(&prev, Some("grey")),
                tail,
            ],
            sub_rows,
        }
    }

    pub fn for_queued(
        (task_id, branch, hold): (&str, Option<&str>, bool),
        profile_label: &str,
        (title, prompt): (Option<&str>, &str),
        (last_error, blocked_reason): (Option<&str>, Option<&str>),
    ) -> Self {
        let (last_error, blocked) = sanitize_task_errors(hold, last_error, blocked_reason);
        let (b_sym, s_lbl, col) = short_queued_badge(hold, last_error.is_some(), blocked.is_some());
        let branch_str = format_short_task_branch(branch, task_id);
        let preview_raw = resolve_task_preview_source(title, prompt);
        let prev = if preview_raw.is_empty() {
            String::new()
        } else {
            format!(
                "\"{}\"",
                middle_ellipsis_preview(&preview_raw, SHORT_PREVIEW_MAX_WIDTH)
            )
        };
        let sub_rows = format_task_error_subline("    ", last_error.as_deref(), blocked.as_deref())
            .into_iter()
            .collect();
        Self {
            cols: [
                short_cell(b_sym, col),
                short_cell("-", Some("grey")),
                short_cell(&branch_str, Some("yellow")),
                short_cell(s_lbl, col),
                short_cell(
                    &format!("[{}]", sanitize_single_line_preview(profile_label)),
                    None,
                ),
                short_cell(&prev, Some("grey")),
                short_cell("", None),
            ],
            sub_rows,
        }
    }

    pub fn for_recent(
        (status, seen): (RunStatus, bool),
        (cep, branch): (&str, &str),
        (start_sha, end_sha): (&str, Option<&str>),
        (preview, duration): (Option<&str>, &str),
        sub_rows: Vec<String>,
    ) -> Self {
        let bp = status.badge();
        let bc = color_str(bp, status.color());
        let icon = if !seen {
            short_precolored(
                &format!("{RUN_UNREAD_SYMBOL} {bp}"),
                format!("{RUN_UNREAD_SYMBOL} {bc}"),
            )
        } else {
            short_precolored(bp, bc)
        };
        let prev = preview
            .filter(|p| !p.is_empty())
            .map(|p| format!("\"{p}\""))
            .unwrap_or_default();
        let dur = non_empty_or_dash(duration);
        Self {
            cols: [
                icon,
                short_cell(&sanitize_single_line_preview(cep), Some("green")),
                short_cell(&sanitize_single_line_preview(branch), None),
                short_cell(status.as_str(), Some(status.color())),
                short_cell(
                    &format!("({})", format_short_commit_state(start_sha, end_sha)),
                    None,
                ),
                short_cell(&prev, Some("grey")),
                short_cell(&dur, Some("grey")),
            ],
            sub_rows,
        }
    }
}

pub fn format_short_subrow(
    title: Option<&str>,
    prompt: &str,
    hold: bool,
    last_error: Option<&str>,
    blocked_reason: Option<&str>,
) -> String {
    let (last_error, blocked) = sanitize_task_errors(hold, last_error, blocked_reason);
    let (b_sym, s_lbl, col) = short_queued_badge(hold, last_error.is_some(), blocked.is_some());
    let (badge, status_label) = match col {
        Some(c) => (color_str(b_sym, c), color_str(s_lbl, c)),
        None => (b_sym.to_string(), s_lbl.to_string()),
    };
    let preview_raw = resolve_task_preview_source(title, prompt);
    let preview = middle_ellipsis_preview(&preview_raw, SHORT_PREVIEW_MAX_WIDTH);
    let mut out = format!(
        "    ↳ {} follow-up ({})  {}",
        badge,
        status_label,
        color_str(&format!("\"{preview}\""), "grey"),
    );
    if let Some(sub) =
        format_task_error_subline("      ", last_error.as_deref(), blocked.as_deref())
    {
        out.push('\n');
        out.push_str(&sub);
    }
    out
}

pub fn render_short_rows(rows: &[ShortRow], indent: &str) -> String {
    let mut widths = [0usize; 6];
    for r in rows {
        for (w, (pw, _)) in widths.iter_mut().zip(&r.cols[..6]) {
            *w = (*w).max(*pw);
        }
    }
    let pad = |(pw, ref s): &(usize, String), w: usize| {
        format!("{s}{}", " ".repeat(w.saturating_sub(*pw)))
    };
    let mut out = String::new();
    for r in rows {
        let has_tail = r.cols[6].0 > 0;
        let has_prev = r.cols[5].0 > 0;
        let c4 = if has_prev || has_tail {
            pad(&r.cols[4], widths[4])
        } else {
            r.cols[4].1.clone()
        };
        let mut line = format!(
            "{indent}{} {}  {}  {}  {c4}",
            pad(&r.cols[0], widths[0]),
            pad(&r.cols[1], widths[1]),
            pad(&r.cols[2], widths[2]),
            pad(&r.cols[3], widths[3]),
        );
        if has_prev || has_tail {
            let c5 = if has_tail {
                pad(&r.cols[5], widths[5])
            } else {
                r.cols[5].1.clone()
            };
            line.push_str(&format!("  {c5}"));
        }
        if has_tail {
            line.push_str(&format!("  {}", r.cols[6].1));
        }
        out.push_str(&line);
        out.push('\n');
        for sub in &r.sub_rows {
            out.push_str(sub);
            out.push('\n');
        }
    }
    out
}

fn resolve_task_profile_label(task: &QueuedTask, config: &EffectiveConfig) -> String {
    let effective_profile = task
        .profile
        .as_deref()
        .or(config.default_profile.as_deref());
    let profile = effective_profile.unwrap_or("(unset)");
    let resolved_model = effective_profile
        .and_then(|p| config.resolve_model(p, task.model.as_deref(), None))
        .or_else(|| {
            task.model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
        });
    format_profile_label(profile, resolved_model.as_deref())
}

/// Render the compact `--short` view with a priority status summary header and display-width-aligned columns.
pub fn render_short_output(
    repo_name: &str,
    active: &[ActiveRunView],
    standalone_queued: &[QueuedTask],
    recent: &[RecentRunView],
    config: &EffectiveConfig,
    blocked_reasons: &std::collections::HashMap<String, String>,
    now: u64,
) -> String {
    let mut active_indices: Vec<usize> = (0..active.len()).collect();
    active_indices.sort_by_key(|&i| {
        (
            marker_attention_priority(active[i].marker.as_deref()),
            std::cmp::Reverse(&active[i].receipt.run_id),
        )
    });

    let mut queued_indices: Vec<usize> = (0..standalone_queued.len()).collect();
    queued_indices.sort_by_key(|&idx| {
        let t = &standalone_queued[idx];
        let blocked = blocked_reasons.get(&t.task_id).map(String::as_str);
        if queued_needs_attention(t.hold, t.last_error.as_deref(), blocked) {
            0u8
        } else if !t.hold {
            1u8
        } else {
            2u8
        }
    });

    let mut counts = ShortSummaryCounts::default();
    let mut rows = Vec::with_capacity(active.len() + standalone_queued.len() + recent.len());
    for idx in active_indices {
        let item = &active[idx];
        let r = &item.receipt;
        counts.record_active(item.marker.as_deref());
        let sub_rows = item
            .pending_tasks
            .iter()
            .map(|t| {
                counts.record_followup(t.hold, t.last_error.as_deref(), None);
                format_short_subrow(
                    t.title.as_deref(),
                    &t.prompt,
                    t.hold,
                    t.last_error.as_deref(),
                    None,
                )
            })
            .collect();
        let preview = r.display_title_or_prompt_preview(SHORT_PREVIEW_MAX_WIDTH);
        let elapsed = item
            .elapsed_secs
            .map(format_duration)
            .unwrap_or_else(|| "-".to_string());
        rows.push(ShortRow::for_active(
            item.marker.as_deref(),
            (&r.cep, &r.branch),
            (&r.profile, r.model.as_deref()),
            (preview.as_deref(), &elapsed, item.attached),
            sub_rows,
        ));
    }
    for idx in queued_indices {
        let t = &standalone_queued[idx];
        let blocked = blocked_reasons.get(&t.task_id).map(String::as_str);
        counts.record_queued(t.hold, t.last_error.as_deref(), blocked);
        let profile_label = resolve_task_profile_label(t, config);
        rows.push(ShortRow::for_queued(
            (&t.task_id, t.branch.as_deref(), t.hold),
            &profile_label,
            (t.title.as_deref(), &t.prompt),
            (t.last_error.as_deref(), blocked),
        ));
    }
    for item in recent {
        let r = &item.receipt;
        counts.record_recent(r.status, r.seen);
        let sub_rows = item
            .pending_tasks
            .iter()
            .map(|t| {
                let blocked = blocked_reasons.get(&t.task_id).map(String::as_str);
                counts.record_followup(t.hold, t.last_error.as_deref(), blocked);
                format_short_subrow(
                    t.title.as_deref(),
                    &t.prompt,
                    t.hold,
                    t.last_error.as_deref(),
                    blocked,
                )
            })
            .collect();
        let preview = r.display_title_or_prompt_preview(SHORT_PREVIEW_MAX_WIDTH);
        let duration = r.duration_label(now);
        rows.push(ShortRow::for_recent(
            (r.status, r.seen),
            (&r.cep, &r.branch),
            (&r.start_sha, r.end_sha.as_deref()),
            (preview.as_deref(), &duration),
            sub_rows,
        ));
    }

    let clean_repo = sanitize_single_line_preview(repo_name);
    let mut out = format!(
        "{} ({})\n",
        color_str(&clean_repo, "bold"),
        counts.format_summary()
    );
    out.push_str(&render_short_rows(&rows, "  "));
    out
}

struct FilteredListViews {
    queued_for_json: Vec<QueuedTask>,
    standalone_queued: Vec<QueuedTask>,
    active: Vec<ActiveRunView>,
    recent: Vec<RecentRunView>,
}

fn queued_task_matches_filters(
    task: &QueuedTask,
    args: &ListArgs,
    blocked_reasons: &std::collections::HashMap<String, String>,
    active_followup_ids: &std::collections::HashSet<String>,
    label_filters: &[LabelFilter],
) -> bool {
    let blocked = (!active_followup_ids.contains(&task.task_id))
        .then(|| blocked_reasons.get(&task.task_id).map(String::as_str))
        .flatten();
    args.matches_task(
        task.hold,
        task.last_error.as_deref(),
        blocked,
        &task.labels,
        label_filters,
    )
}

#[cfg(test)]
fn filter_and_limit_list_views(
    queued: Vec<QueuedTask>,
    active: Vec<ActiveRunView>,
    recent: Vec<RecentRunView>,
    args: &ListArgs,
    blocked_reasons: &std::collections::HashMap<String, String>,
) -> FilteredListViews {
    let label_filters = parse_label_filters(&args.filter).unwrap_or_default();
    filter_and_limit_list_views_with_labels(
        queued,
        active,
        recent,
        args,
        blocked_reasons,
        &label_filters,
    )
}

fn filter_and_limit_list_views_with_labels(
    queued: Vec<QueuedTask>,
    mut active: Vec<ActiveRunView>,
    mut recent: Vec<RecentRunView>,
    args: &ListArgs,
    blocked_reasons: &std::collections::HashMap<String, String>,
    label_filters: &[LabelFilter],
) -> FilteredListViews {
    let active_followup_ids: std::collections::HashSet<String> = active
        .iter()
        .flat_map(|item| item.pending_tasks.iter().map(|t| t.task_id.clone()))
        .collect();

    if args.has_status_or_attention_filters() || !label_filters.is_empty() {
        active.retain(|item| {
            args.matches_active(item.marker.as_deref(), &item.receipt.labels, label_filters)
                || item.pending_tasks.iter().any(|t| {
                    args.matches_task(
                        t.hold,
                        t.last_error.as_deref(),
                        None,
                        &t.labels,
                        label_filters,
                    )
                })
        });
        recent.retain(|item| {
            args.matches_stopped(
                item.receipt.status,
                item.receipt.seen,
                &item.receipt.labels,
                label_filters,
            ) || item.pending_tasks.iter().any(|t| {
                let blocked = blocked_reasons.get(&t.task_id).map(String::as_str);
                args.matches_task(
                    t.hold,
                    t.last_error.as_deref(),
                    blocked,
                    &t.labels,
                    label_filters,
                )
            })
        });
    }

    if !args.all {
        truncate_recent_runs(&mut recent, args.limit);
    }

    let standalone_queued: Vec<QueuedTask> = filter_standalone_queued(&queued, &active, &recent)
        .into_iter()
        .filter(|task| {
            queued_task_matches_filters(
                task,
                args,
                blocked_reasons,
                &active_followup_ids,
                label_filters,
            )
        })
        .cloned()
        .collect();

    let queued_for_json = if args.has_status_or_attention_filters() || !label_filters.is_empty() {
        queued
            .iter()
            .filter(|task| {
                queued_task_matches_filters(
                    task,
                    args,
                    blocked_reasons,
                    &active_followup_ids,
                    label_filters,
                )
            })
            .cloned()
            .collect()
    } else {
        queued
    };

    FilteredListViews {
        queued_for_json,
        standalone_queued,
        active,
        recent,
    }
}

pub fn truncate_pinned<T>(items: &mut Vec<T>, limit: usize, is_pinned: impl Fn(&T) -> bool) {
    if items.len() <= limit {
        return;
    }
    if limit == 0 {
        items.clear();
        return;
    }
    let pinned_count = items.iter().filter(|r| is_pinned(r)).count();
    let mut unpinned_budget = limit.saturating_sub(pinned_count);
    items.retain(|r| {
        if is_pinned(r) {
            true
        } else if unpinned_budget > 0 {
            unpinned_budget -= 1;
            true
        } else {
            false
        }
    });
}

fn truncate_recent_runs(recent: &mut Vec<RecentRunView>, limit: usize) {
    truncate_pinned(recent, limit, |r| !r.pending_tasks.is_empty());
}

fn filter_standalone_queued<'a>(
    queued: &'a [QueuedTask],
    active: &[ActiveRunView],
    recent: &[RecentRunView],
) -> Vec<&'a QueuedTask> {
    let displayed_receipts: Vec<RunReceipt> = active
        .iter()
        .map(|a| a.receipt.clone())
        .chain(recent.iter().map(|r| r.receipt.clone()))
        .collect();
    queued
        .iter()
        .filter(|task| resolve_same_session_parent(task, &displayed_receipts).is_none())
        .collect()
}

fn format_turns_suffix(receipt: &RunReceipt) -> String {
    let turn_count = receipt.effective_turns().len();
    if turn_count > 1 {
        format!("  ({} turns)", turn_count)
    } else {
        String::new()
    }
}

fn format_active_run_lines(item: &ActiveRunView) -> String {
    let r = &item.receipt;
    let marker = item
        .marker
        .as_deref()
        .map(sanitize_single_line_preview)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| AGENT_WORKING_SYMBOL.to_string());
    let elapsed = item
        .elapsed_secs
        .map(format_duration)
        .unwrap_or_else(|| "-".to_string());
    let profile_label = match r.model.as_deref() {
        Some(model) => format!("{}:{}", r.profile, model),
        None => r.profile.clone(),
    };
    let turns_suffix = format_turns_suffix(r);
    let labels_suffix = format_labels_suffix(&r.labels);
    let attachment_label = if item.attached {
        color_str("👀 attached", "cyan")
    } else {
        color_str("detached", "grey")
    };
    let mut out = format!(
        "  {} {}  {}  {}  [{}]{}{}  {}  {}",
        marker,
        color_str(&r.run_id, "cyan"),
        color_str(&r.cep, "green"),
        r.branch,
        profile_label,
        turns_suffix,
        labels_suffix,
        attachment_label,
        color_str(&elapsed, "grey"),
    );
    for task in &item.pending_tasks {
        out.push('\n');
        out.push_str(&format_attached_followup_line(task, None));
    }
    out
}

#[cfg(test)]
fn format_recent_run_lines(item: &RecentRunView, now: u64) -> String {
    format_recent_run_lines_with_blocked(item, now, &std::collections::HashMap::new())
}

pub fn format_recent_line(
    (seen, status): (bool, RunStatus),
    (run_id, target, branch): (&str, &str, &str),
    (start_sha, end_sha): (&str, Option<&str>),
    (turn_count, duration): (usize, &str),
    labels: &Labels,
) -> String {
    let unread = if !seen {
        format!("{} ", RUN_UNREAD_SYMBOL)
    } else {
        "  ".to_string()
    };
    let badge = color_str(status.badge(), status.color());
    let status_label = color_str(&format!("{:<10}", status.as_str()), status.color());
    let commit_state = format_short_commit_state(start_sha, end_sha);
    let turns_suffix = if turn_count > 1 {
        format!("  ({} turns)", turn_count)
    } else {
        String::new()
    };
    let labels_suffix = format_labels_suffix(labels);
    let duration_str = non_empty_or_dash(duration);
    format!(
        "  {}{} {}  {}  {}  {}  ({}){}{}  {}",
        unread,
        badge,
        color_str(&sanitize_single_line_preview(run_id), "cyan"),
        status_label,
        color_str(&sanitize_single_line_preview(target), "green"),
        sanitize_single_line_preview(branch),
        commit_state,
        turns_suffix,
        labels_suffix,
        color_str(&duration_str, "grey"),
    )
}

fn format_recent_run_lines_with_blocked(
    item: &RecentRunView,
    now: u64,
    blocked_reasons: &std::collections::HashMap<String, String>,
) -> String {
    let r = &item.receipt;
    let duration = r.duration_label(now);
    let mut out = format_recent_line(
        (r.seen, r.status),
        (&r.run_id, &r.cep, &r.branch),
        (&r.start_sha, r.end_sha.as_deref()),
        (r.effective_turns().len(), &duration),
        &r.labels,
    );
    for task in &item.pending_tasks {
        let blocked = blocked_reasons.get(&task.task_id).map(String::as_str);
        out.push('\n');
        out.push_str(&format_attached_followup_line(task, blocked));
    }
    out
}

pub fn format_followup_line(
    task_id: &str,
    title: Option<&str>,
    prompt: &str,
    hold: bool,
    last_error: Option<&str>,
    blocked_reason: Option<&str>,
) -> String {
    let clean_id = sanitize_single_line_preview(task_id);
    let (last_error, blocked) = sanitize_task_errors(hold, last_error, blocked_reason);
    let badge = standard_queued_badge(hold, last_error.is_some());
    let status_label = if hold {
        format!("queued follow-up  {}", color_str("(on hold)", "yellow"))
    } else {
        "queued follow-up".to_string()
    };
    let preview_source = resolve_task_preview_source(title, prompt);
    let preview = first_line_preview(&preview_source, 60);
    let mut out = format!(
        "    ↳ {} {}  {}  {}",
        badge,
        color_str(&clean_id, "cyan"),
        status_label,
        color_str(&format!("\"{}\"", preview), "grey"),
    );
    if let Some(sub) =
        format_task_error_subline("      ", last_error.as_deref(), blocked.as_deref())
    {
        out.push('\n');
        out.push_str(&sub);
    }
    out
}

fn format_attached_followup_line(task: &QueuedTask, blocked_reason: Option<&str>) -> String {
    format_followup_line(
        &task.task_id,
        task.title.as_deref(),
        &task.prompt,
        task.hold,
        task.last_error.as_deref(),
        blocked_reason,
    )
}

#[cfg(test)]
fn format_queued_task_line(task: &QueuedTask, config: &EffectiveConfig) -> String {
    format_queued_task_line_with_blocked(task, config, None)
}

pub fn format_queued_line(
    (task_id, branch, hold): (&str, Option<&str>, bool),
    profile_label: &str,
    labels: &Labels,
    (title, prompt): (Option<&str>, &str),
    (last_error, blocked_reason): (Option<&str>, Option<&str>),
) -> String {
    let clean_id = sanitize_single_line_preview(task_id);
    let branch_clean = branch
        .map(sanitize_single_line_preview)
        .filter(|s| !s.is_empty());
    let branch = branch_clean.as_deref().unwrap_or("(auto)");
    let (last_error, blocked) = sanitize_task_errors(hold, last_error, blocked_reason);
    let badge = standard_queued_badge(hold, last_error.is_some());
    let hold_suffix = if hold {
        format!("  {}", color_str("(on hold)", "yellow"))
    } else {
        String::new()
    };
    let labels_suffix = format_labels_suffix(labels);
    let preview_source = resolve_task_preview_source(title, prompt);
    let preview = first_line_preview(&preview_source, 60);
    let mut out = format!(
        "  {} {}  {}  [{}]{}{}  {}",
        badge,
        color_str(&clean_id, "cyan"),
        color_str(branch, "yellow"),
        sanitize_single_line_preview(profile_label),
        hold_suffix,
        labels_suffix,
        color_str(&preview, "grey"),
    );
    if let Some(sub) = format_task_error_subline("    ", last_error.as_deref(), blocked.as_deref())
    {
        out.push('\n');
        out.push_str(&sub);
    }
    out
}

fn format_queued_task_line_with_blocked(
    task: &QueuedTask,
    config: &EffectiveConfig,
    blocked_reason: Option<&str>,
) -> String {
    let profile_label = resolve_task_profile_label(task, config);
    format_queued_line(
        (&task.task_id, task.branch.as_deref(), task.hold),
        &profile_label,
        &task.labels,
        (task.title.as_deref(), &task.prompt),
        (task.last_error.as_deref(), blocked_reason),
    )
}

pub fn format_profile_label(profile: &str, model: Option<&str>) -> String {
    let clean_profile = sanitize_single_line_preview(profile);
    let profile_str = if clean_profile.is_empty() {
        "(unset)".to_string()
    } else {
        clean_profile
    };
    match model
        .map(sanitize_single_line_preview)
        .filter(|s| !s.is_empty())
    {
        Some(m) => format!("{profile_str}:{m}"),
        None => profile_str,
    }
}

pub fn format_labels_suffix(labels: &Labels) -> String {
    if labels.is_empty() {
        String::new()
    } else {
        let clean = sanitize_single_line_preview(&format_labels_display(labels));
        if clean.is_empty() {
            String::new()
        } else {
            format!("  [{}]", color_str(&clean, "magenta"))
        }
    }
}

pub fn format_short_commit_state(start_sha: &str, end_sha: Option<&str>) -> String {
    let start_clean = sanitize_single_line_preview(start_sha);
    let start_short = short_sha(&start_clean);
    match end_sha
        .map(sanitize_single_line_preview)
        .filter(|s| !s.is_empty())
    {
        Some(end) if end != start_clean => format!("{}..{}", start_short, short_sha(&end)),
        Some(_) => "no commits".to_string(),
        None => "no end sha".to_string(),
    }
}

fn marker_attention_priority(marker: Option<&str>) -> u8 {
    resolve_active_marker(marker).attention_priority()
}

fn sort_active_runs_by_attention(active: &mut [ActiveRunView]) {
    active.sort_by(|a, b| {
        marker_attention_priority(a.marker.as_deref())
            .cmp(&marker_attention_priority(b.marker.as_deref()))
            .then_with(|| b.receipt.run_id.cmp(&a.receipt.run_id))
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_active_view(run_id: &str, cep: &str, marker: Option<&str>) -> ActiveRunView {
        ActiveRunView {
            receipt: RunReceipt {
                tmux_session: format!("saisonnier-{}", run_id),
                interactive: true,
                ..RunReceipt::sample_for_test(
                    run_id,
                    cep,
                    &format!("feat/{}", cep),
                    RunStatus::Running,
                )
            },
            marker: marker.map(str::to_string),
            elapsed_secs: Some(10),
            attached: false,
            pending_tasks: Vec::new(),
        }
    }

    #[test]
    fn test_sort_active_runs_orders_blocked_then_waiting_then_working_with_newest_first() {
        let mut active = vec![
            sample_active_view("20261130-010000-work1", "syrah", Some("🤖")),
            sample_active_view("20261130-020000-wait1", "merlot", Some("💬")),
            sample_active_view("20261130-030000-work2", "pinot", None),
            sample_active_view("20261130-040000-block1", "gamay", Some("❓")),
            sample_active_view("20261130-050000-wait2", "chenin", Some("💬")),
        ];

        sort_active_runs_by_attention(&mut active);

        let ordered_ids: Vec<&str> = active.iter().map(|v| v.receipt.run_id.as_str()).collect();
        assert_eq!(
            ordered_ids,
            vec![
                "20261130-040000-block1",
                "20261130-050000-wait2",
                "20261130-020000-wait1",
                "20261130-030000-work2",
                "20261130-010000-work1",
            ]
        );
    }

    #[test]
    fn test_format_queued_task_line_renders_needs_fix_and_last_error_only_when_present() {
        let config = EffectiveConfig::default();

        let mut ready_task = QueuedTask::sample_for_test("20261202-0001-ready", "Ready prompt");
        ready_task.branch = Some("feat/ready".to_string());
        let ready_rendered = format_queued_task_line(&ready_task, &config);
        assert!(ready_rendered.contains("20261202-0001-ready"));
        assert!(!ready_rendered.contains("⚠ [needs fix]"));
        assert!(!ready_rendered.contains("(on hold)"));
        assert!(!ready_rendered.contains("↳"));

        let blocked_rendered = format_queued_task_line_with_blocked(
            &ready_task,
            &config,
            Some("branch 'feat/ready' is checked out in worktree 'my-repo' (main worktree)"),
        );
        assert!(blocked_rendered.contains(
            "↳ waiting: branch 'feat/ready' is checked out in worktree 'my-repo' (main worktree)"
        ));

        let mut held_task = QueuedTask::sample_for_test("20261202-0002-held", "Held prompt");
        held_task.branch = Some("feat/held".to_string());
        held_task.hold = true;
        held_task.last_error = Some("   ".to_string());
        let held_rendered = format_queued_task_line(&held_task, &config);
        assert!(held_rendered.contains("(on hold)"));
        assert!(!held_rendered.contains("⚠ [needs fix]"));
        assert!(!held_rendered.contains("↳"));

        let mut error_task = QueuedTask::sample_for_test("20261202-0003-err", "Broken prompt");
        error_task.branch = Some("feat/broken".to_string());
        error_task.hold = true;
        error_task.last_error =
            Some("Base ref 'nonexistent-base-ref' does not resolve to a valid commit.".to_string());
        let error_rendered = format_queued_task_line(&error_task, &config);
        assert!(error_rendered.contains("⚠ [needs fix]"));
        assert!(error_rendered.contains("(on hold)"));
        assert!(error_rendered
            .contains("Base ref 'nonexistent-base-ref' does not resolve to a valid commit."));

        // Partition standalone queued tasks vs. attached pending_tasks, format (N turns) and ↳ rows,
        // retain sessions with pending_tasks during truncation, and serialize pending_tasks in JSON.
        let mut r1 = RunReceipt::sample_for_test(
            "20261204-0001-r1",
            "syrah",
            "feat/session-1",
            RunStatus::Completed,
        );
        r1.end_sha = Some("2222222222222222222222222222222222222222".to_string());
        r1.ensure_initial_turn_recorded();
        let mut t2 = r1.turns[0].clone();
        t2.turn_id = "20261204-0002-turn2".to_string();
        r1.turns.push(t2);

        let mut r2 = RunReceipt::sample_for_test(
            "20261204-0000-r2",
            "merlot",
            "feat/session-2",
            RunStatus::Paused,
        );
        r2.ensure_initial_turn_recorded();

        let mut attached_ready =
            QueuedTask::sample_for_test("20261204-0010-followup1", "Add follow-up tests");
        attached_ready.branch = Some("feat/session-1".to_string());
        attached_ready.continue_from = Some(r1.run_id.clone());

        let mut attached_held =
            QueuedTask::sample_for_test("20261204-0011-followup2", "Resume paused work");
        attached_held.branch = Some("feat/session-2".to_string());
        attached_held.paused_from_run = Some(r2.run_id.clone());
        attached_held.hold = true;
        attached_held.last_error = Some("Worktree busy".to_string());

        let queued = vec![
            ready_task.clone(),
            attached_ready.clone(),
            attached_held.clone(),
        ];
        let mut recent = vec![
            RecentRunView {
                receipt: r1.clone(),
                pending_tasks: vec![attached_ready.clone()],
            },
            RecentRunView {
                receipt: RunReceipt::sample_for_test(
                    "20261204-0000-unpinned",
                    "pinot",
                    "feat/unpinned",
                    RunStatus::Completed,
                ),
                pending_tasks: Vec::new(),
            },
            RecentRunView {
                receipt: r2.clone(),
                pending_tasks: vec![attached_held.clone()],
            },
        ];

        // Truncating to limit=2 retains both sessions that have pending_tasks and drops the unpinned one.
        truncate_recent_runs(&mut recent, 2);
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[0].receipt.run_id, r1.run_id);
        assert_eq!(recent[1].receipt.run_id, r2.run_id);

        let standalone = filter_standalone_queued(&queued, &[], &recent);
        assert_eq!(standalone, vec![&ready_task]);

        let r1_rendered = format_recent_run_lines(&recent[0], 100);
        let r1_plain = console::strip_ansi_codes(&r1_rendered);
        assert!(r1_plain.contains("(2 turns)"));
        assert!(r1_plain.contains(
            "    ↳ • 20261204-0010-followup1  queued follow-up  \"Add follow-up tests\""
        ));

        let r2_rendered = format_recent_run_lines(&recent[1], 100);
        assert!(!r2_rendered.contains("turns)"));
        assert!(r2_rendered.contains("⚠ [needs fix]"));
        assert!(r2_rendered.contains("queued follow-up"));
        assert!(r2_rendered.contains("(on hold)"));
        assert!(r2_rendered.contains("↳ Worktree busy"));

        // Sanitize multi-line and ANSI-colored preview_source, last_error, and blocked_reason in standard-view helpers.
        let mut dirty_task = QueuedTask::sample_for_test(
            "20261204-0012-dirty",
            "\n\x1b[31mFirst\x07 line\r\nSecond line",
        );
        dirty_task.title = Some("  \x1b[32mTitle line 1\r\nTitle line 2\x1b[0m...  ".to_string());
        dirty_task.last_error = Some("\x1b[31mError line 1\r\nError line 2\x07\x1b[0m".to_string());
        let dirty_queued_line = format_queued_task_line(&dirty_task, &config);
        let dirty_queued_plain = console::strip_ansi_codes(&dirty_queued_line);
        assert!(dirty_queued_plain.contains("Title line 1 Title line 2"));
        assert!(dirty_queued_plain.contains("↳ Error line 1 Error line 2"));
        assert!(!dirty_queued_plain
            .chars()
            .any(|c| c != '\n' && c.is_control()));
        assert_eq!(dirty_queued_plain.lines().count(), 2);

        dirty_task.title = None;
        dirty_task.last_error = None;
        let dirty_blocked_followup = format_attached_followup_line(
            &dirty_task,
            Some("\x1b[33mCollision line 1\r\nCollision line 2\x07\x1b[0m"),
        );
        let dirty_blocked_plain = console::strip_ansi_codes(&dirty_blocked_followup);
        assert!(dirty_blocked_plain.contains("\"First line\""));
        assert!(!dirty_blocked_plain.contains("Second line"));
        assert!(dirty_blocked_plain.contains("↳ waiting: Collision line 1 Collision line 2"));
        assert_eq!(dirty_blocked_plain.lines().count(), 2);

        let report_json = serde_json::to_value(StatusReport {
            queued,
            active: Vec::new(),
            recent,
        })
        .unwrap();
        assert_eq!(report_json["queued"].as_array().unwrap().len(), 3);
        assert_eq!(
            report_json["recent"][0]["pending_tasks"][0]["task_id"],
            "20261204-0010-followup1"
        );
        assert_eq!(
            report_json["recent"][0]["turns"].as_array().unwrap().len(),
            2
        );
    }

    #[test]
    fn test_status_filter_value_enum_aliases_and_matching_predicates() {
        let parse_cases = [
            ("running", StatusFilter::Running, "running"),
            ("RUNNING", StatusFilter::Running, "running"),
            ("working", StatusFilter::Working, "working"),
            ("blocked", StatusFilter::Blocked, "blocked"),
            ("waiting", StatusFilter::Waiting, "waiting"),
            ("paused", StatusFilter::Paused, "paused"),
            ("completed", StatusFilter::Completed, "completed"),
            ("no_changes", StatusFilter::NoChanges, "no_changes"),
            ("no-changes", StatusFilter::NoChanges, "no_changes"),
            ("dirty", StatusFilter::Dirty, "dirty"),
            ("failed", StatusFilter::Failed, "failed"),
            ("crashed", StatusFilter::Crashed, "crashed"),
            ("cancelled", StatusFilter::Cancelled, "cancelled"),
            ("canceled", StatusFilter::Cancelled, "cancelled"),
            ("queued", StatusFilter::Queued, "queued"),
            ("ready", StatusFilter::Ready, "ready"),
            ("held", StatusFilter::Held, "held"),
            ("hold", StatusFilter::Held, "held"),
            ("needs_fix", StatusFilter::NeedsFix, "needs_fix"),
            ("needs-fix", StatusFilter::NeedsFix, "needs_fix"),
            ("error", StatusFilter::NeedsFix, "needs_fix"),
        ];
        for (input, expected, canonical) in parse_cases {
            let parsed = StatusFilter::from_str(input, true).unwrap();
            assert_eq!(parsed, expected, "input: {input}");
            assert_eq!(parsed.as_str(), canonical);
        }
        assert!(StatusFilter::from_str("unknown_status", true).is_err());

        // Active run matching normalizes None, empty, and whitespace markers to Working.
        for empty_or_working in [None, Some(""), Some("   "), Some("🤖")] {
            assert!(StatusFilter::Running.matches_active(empty_or_working));
            assert!(StatusFilter::Working.matches_active(empty_or_working));
            assert!(!StatusFilter::Blocked.matches_active(empty_or_working));
            assert!(!StatusFilter::Waiting.matches_active(empty_or_working));
            assert!(!StatusFilter::Completed.matches_active(empty_or_working));
            assert!(!StatusFilter::Queued.matches_active(empty_or_working));
        }
        assert!(StatusFilter::Running.matches_active(Some("❓")));
        assert!(StatusFilter::Blocked.matches_active(Some("❓")));
        assert!(!StatusFilter::Working.matches_active(Some("❓")));
        assert!(!StatusFilter::Waiting.matches_active(Some("❓")));

        assert!(StatusFilter::Running.matches_active(Some("💬")));
        assert!(StatusFilter::Waiting.matches_active(Some("💬")));
        assert!(!StatusFilter::Working.matches_active(Some("💬")));
        assert!(!StatusFilter::Blocked.matches_active(Some("💬")));

        for other_marker in [Some("⚠️"), Some("🔧")] {
            assert!(StatusFilter::Running.matches_active(other_marker));
            assert!(!StatusFilter::Working.matches_active(other_marker));
            assert!(!StatusFilter::Blocked.matches_active(other_marker));
            assert!(!StatusFilter::Waiting.matches_active(other_marker));
        }

        // Stopped run matching (including both `paused` and `held` matching RunStatus::Paused).
        let stopped_cases = [
            (
                RunStatus::Paused,
                &[StatusFilter::Paused, StatusFilter::Held][..],
            ),
            (RunStatus::Completed, &[StatusFilter::Completed][..]),
            (RunStatus::NoChanges, &[StatusFilter::NoChanges][..]),
            (RunStatus::Dirty, &[StatusFilter::Dirty][..]),
            (RunStatus::Failed, &[StatusFilter::Failed][..]),
            (RunStatus::Crashed, &[StatusFilter::Crashed][..]),
            (RunStatus::Cancelled, &[StatusFilter::Cancelled][..]),
            (RunStatus::Running, &[][..]),
        ];
        let all_filters = [
            StatusFilter::Running,
            StatusFilter::Working,
            StatusFilter::Blocked,
            StatusFilter::Waiting,
            StatusFilter::Paused,
            StatusFilter::Completed,
            StatusFilter::NoChanges,
            StatusFilter::Dirty,
            StatusFilter::Failed,
            StatusFilter::Crashed,
            StatusFilter::Cancelled,
            StatusFilter::Queued,
            StatusFilter::Ready,
            StatusFilter::Held,
            StatusFilter::NeedsFix,
        ];
        for (status, matching_filters) in stopped_cases {
            for filter in all_filters {
                assert_eq!(
                    filter.matches_stopped(status),
                    matching_filters.contains(&filter),
                    "filter {filter:?} vs status {status:?}"
                );
            }
        }

        // Queued task matching.
        let mut task = QueuedTask::sample_for_test("20261208-0001-q", "Prompt");
        assert!(StatusFilter::Queued.matches_queued(&task));
        assert!(StatusFilter::Ready.matches_queued(&task));
        assert!(!StatusFilter::Held.matches_queued(&task));
        assert!(!StatusFilter::NeedsFix.matches_queued(&task));
        assert!(!StatusFilter::Running.matches_queued(&task));

        task.hold = true;
        task.last_error = Some("   ".to_string());
        assert!(StatusFilter::Queued.matches_queued(&task));
        assert!(!StatusFilter::Ready.matches_queued(&task));
        assert!(StatusFilter::Held.matches_queued(&task));
        assert!(!StatusFilter::NeedsFix.matches_queued(&task));

        task.last_error = Some("Base ref does not resolve".to_string());
        assert!(StatusFilter::Queued.matches_queued(&task));
        assert!(!StatusFilter::Ready.matches_queued(&task));
        assert!(StatusFilter::Held.matches_queued(&task));
        assert!(StatusFilter::NeedsFix.matches_queued(&task));

        // Attention predicates and `(auto #<last-4>)` fallback.
        for m in [None, Some(""), Some("  "), Some("🤖")] {
            assert!(!active_needs_attention(m));
        }
        for m in [Some("❓"), Some("💬"), Some("⚠️"), Some("🔧")] {
            assert!(active_needs_attention(m));
        }
        for (st, seen, exp) in [
            (RunStatus::Running, false, false),
            (RunStatus::Running, true, false),
            (RunStatus::Completed, false, true),
            (RunStatus::Completed, true, false),
            (RunStatus::Cancelled, false, true),
            (RunStatus::Cancelled, true, false),
        ] {
            assert_eq!(stopped_needs_attention(st, seen), exp);
        }
        for st in [
            RunStatus::Failed,
            RunStatus::Crashed,
            RunStatus::Dirty,
            RunStatus::Paused,
            RunStatus::NoChanges,
        ] {
            assert!(stopped_needs_attention(st, false) && stopped_needs_attention(st, true));
        }
        assert!(!queued_needs_attention(false, None, None));
        assert!(!queued_needs_attention(true, Some("  "), Some("collision")));
        assert!(queued_needs_attention(false, None, Some("collision")));
        assert!(queued_needs_attention(true, Some("bad base"), None));
        assert!(queued_needs_attention(false, Some("bad base"), None));
        for (br, tid, exp) in [
            (Some("feat/auth"), "20261208-0001-a1b2", "feat/auth"),
            (None, "20261208-0001-a1b2", "(auto #a1b2)"),
            (Some("   "), "20261208-日本語🎉", "(auto #日本語🎉)"),
            (None, "xy", "(auto #xy)"),
            (None, "   ", "(auto)"),
        ] {
            assert_eq!(format_short_task_branch(br, tid), exp);
        }
    }

    fn a_ids(views: &[ActiveRunView]) -> Vec<&str> {
        views.iter().map(|a| a.receipt.run_id.as_str()).collect()
    }
    fn r_ids(views: &[RecentRunView]) -> Vec<&str> {
        views.iter().map(|r| r.receipt.run_id.as_str()).collect()
    }
    fn q_ids(tasks: &[QueuedTask]) -> Vec<&str> {
        tasks.iter().map(|t| t.task_id.as_str()).collect()
    }
    fn args_with(f: impl FnOnce(&mut ListArgs)) -> ListArgs {
        let mut a = ListArgs::default();
        f(&mut a);
        a
    }
    fn q_task(
        id: &str,
        branch: Option<&str>,
        parent: Option<&str>,
        hold: bool,
        err: Option<&str>,
    ) -> QueuedTask {
        let mut t = QueuedTask::sample_for_test(id, "Task prompt");
        t.branch = branch.map(str::to_string);
        t.continue_from = parent.map(str::to_string);
        t.hold = hold;
        t.last_error = err.map(str::to_string);
        t
    }
    fn r_view(
        id: &str,
        cep: &str,
        status: RunStatus,
        seen: bool,
        pending_tasks: Vec<QueuedTask>,
    ) -> RecentRunView {
        let mut receipt = RunReceipt::sample_for_test(id, cep, &format!("feat/{cep}"), status);
        receipt.seen = seen;
        receipt.title = Some(format!("Title for {cep}"));
        RecentRunView {
            receipt,
            pending_tasks,
        }
    }

    #[test]
    fn test_filter_before_limit_intersection_parent_retention_and_json_output() {
        use RunStatus::{Completed as Comp, Failed};
        let empty_blk = std::collections::HashMap::new();
        let recent_runs: Vec<RecentRunView> = (3..=7)
            .rev()
            .map(|i| r_view(&format!("r{i}-comp"), "syrah", Comp, true, vec![]))
            .chain(
                [2, 1]
                    .into_iter()
                    .map(|i| r_view(&format!("r{i}-fail"), "merlot", Failed, true, vec![])),
            )
            .collect();
        let failed_args = args_with(|a| {
            a.status = vec![StatusFilter::Failed];
            a.limit = 2;
        });
        let filtered_failed =
            filter_and_limit_list_views(vec![], vec![], recent_runs, &failed_args, &empty_blk);
        assert_eq!(r_ids(&filtered_failed.recent), vec!["r2-fail", "r1-fail"]);

        let f_err = q_task(
            "f-err",
            Some("feat/syrah"),
            Some("p-err"),
            true,
            Some("Err"),
        );
        let f_blk = q_task("f-blk", Some("feat/merlot"), Some("p-blk"), false, None);
        let f_ok = q_task("f-ok", Some("feat/pinot"), Some("p-ok"), false, None);
        let fa_col = q_task("fa-col", Some("feat/gamay"), Some("a-work"), false, None);
        let fa_err = q_task(
            "fa-err",
            Some("feat/chenin"),
            Some("a-err"),
            true,
            Some("Err"),
        );
        let q_ok = q_task("q-ok", Some("feat/q-ok"), None, false, None);
        let q_err = q_task("q-err", Some("feat/q-err"), None, true, Some("Bad base"));

        let mut act_work = sample_active_view("a-work", "gamay", Some("🤖"));
        act_work.pending_tasks = vec![fa_col.clone()];
        let mut act_err = sample_active_view("a-err", "chenin", Some("🤖"));
        act_err.pending_tasks = vec![fa_err.clone()];

        let blk = std::collections::HashMap::from([
            ("f-blk".to_string(), "checked out in main".to_string()),
            ("fa-col".to_string(), "checked out in gamay".to_string()),
        ]);
        let all_q = vec![
            f_err.clone(),
            f_blk.clone(),
            f_ok.clone(),
            fa_col,
            fa_err,
            q_ok,
            q_err,
        ];
        let make_rec = || {
            vec![
                r_view("p-err", "syrah", Comp, true, vec![f_err.clone()]),
                r_view("p-blk", "merlot", Comp, true, vec![f_blk.clone()]),
                r_view("p-ok", "pinot", Comp, true, vec![f_ok.clone()]),
            ]
        };
        let make_act = || vec![act_work.clone(), act_err.clone()];

        let attn_args = args_with(|a| a.attention = true);
        let attn =
            filter_and_limit_list_views(all_q.clone(), make_act(), make_rec(), &attn_args, &blk);
        assert_eq!(a_ids(&attn.active), vec!["a-err"]);
        assert_eq!(r_ids(&attn.recent), vec!["p-err", "p-blk"]);
        assert_eq!(q_ids(&attn.standalone_queued), vec!["q-err"]);

        let au_args = args_with(|a| {
            a.attention = true;
            a.unread = true;
        });
        let au = filter_and_limit_list_views(all_q.clone(), make_act(), make_rec(), &au_args, &blk);
        assert!(au.active.is_empty() && au.recent.is_empty() && au.queued_for_json.is_empty());

        let cross_rec = vec![r_view("p-ok", "pinot", Comp, false, vec![f_ok.clone()])];
        for (att, unr) in [(true, false), (false, true)] {
            let ca = args_with(|a| {
                a.attention = att;
                a.unread = unr;
                a.status = vec![StatusFilter::Ready];
            });
            let cv = filter_and_limit_list_views(
                vec![f_ok.clone()],
                vec![],
                cross_rec.clone(),
                &ca,
                &blk,
            );
            assert!(cv.recent.is_empty() && cv.standalone_queued.is_empty());
        }

        let unfilt = filter_and_limit_list_views(
            all_q.clone(),
            make_act(),
            make_rec(),
            &ListArgs::default(),
            &blk,
        );
        assert_eq!(unfilt.queued_for_json.len(), all_q.len());

        let nf_args = args_with(|a| a.status = vec![StatusFilter::NeedsFix]);
        let nf = filter_and_limit_list_views(all_q, make_act(), make_rec(), &nf_args, &blk);
        assert_eq!(q_ids(&nf.queued_for_json), vec!["f-err", "fa-err", "q-err"]);

        let tmp = tempfile::tempdir().unwrap();
        let store = crate::store::VignobleStore::from_git_common_dir(tmp.path());
        store.ensure_dirs().unwrap();
        let ctx = ExecutionContext {
            git: git_core::GitRunner::new(tmp.path(), false),
            main_repo_root: tmp.path().to_path_buf(),
            repo_name: "web-ui".to_string(),
            store,
            config: EffectiveConfig::default(),
        };

        for (id, cep, branch, status, seen, label_val) in [
            (
                "r-auth-fail",
                "syrah",
                "feat/auth-fail",
                Failed,
                false,
                Some("auth"),
            ),
            (
                "r-auth-seen",
                "merlot",
                "feat/auth-seen-fail",
                Failed,
                true,
                Some("auth"),
            ),
            (
                "r-bill-fail",
                "pinot",
                "feat/bill-fail",
                Failed,
                false,
                Some("billing"),
            ),
            ("r-unlabeled", "gamay", "feat/unlabeled", Comp, true, None),
        ] {
            let mut r = RunReceipt::sample_for_test(id, cep, branch, status);
            r.seen = seen;
            if let Some(v) = label_val {
                r.labels.insert("feature".to_string(), vec![v.to_string()]);
            }
            ctx.store.write_receipt(&r).unwrap();
        }
        for (id, branch, parent) in [
            ("q-auth", "feat/q-auth", None),
            ("f-labeled", "feat/unlabeled", Some("r-unlabeled")),
        ] {
            let mut q = q_task(id, Some(branch), parent, true, Some("Bad base"));
            q.labels
                .insert("feature".to_string(), vec!["auth".to_string()]);
            ctx.store.write_task(&q).unwrap();
        }

        let mut i_args = au_args;
        i_args.filter = vec!["feature:auth".to_string()];
        i_args.status = vec![StatusFilter::Failed, StatusFilter::NeedsFix];
        let l_filters = parse_label_filters(&i_args.filter).unwrap();
        let snap = collect_list_snapshot(&ctx, &i_args, &l_filters).unwrap();
        assert!(
            snap.filtered.queued_for_json.is_empty() && snap.filtered.standalone_queued.is_empty()
        );
        assert_eq!(r_ids(&snap.filtered.recent), vec!["r-auth-fail"]);

        let std_plain =
            console::strip_ansi_codes(&render_list_frame(&ctx, &i_args, &l_filters).unwrap())
                .into_owned();
        assert!(std_plain.contains("r-auth-fail"));
        for ex in ["r-auth-seen", "r-bill-fail", "q-auth"] {
            assert!(!std_plain.contains(ex));
        }

        let mut short_args = i_args;
        short_args.short = true;
        let short_plain =
            console::strip_ansi_codes(&render_list_frame(&ctx, &short_args, &l_filters).unwrap())
                .into_owned();
        assert!(short_plain.starts_with("web-ui (✨ 1  ✖ 1)\n"));
        assert!(
            short_plain.contains("feat/auth-fail") && !short_plain.contains("feat/auth-seen-fail")
        );

        let mut p_args = attn_args;
        p_args.filter = vec!["feature:auth".to_string()];
        let snap_parent = collect_list_snapshot(&ctx, &p_args, &l_filters).unwrap();
        assert!(r_ids(&snap_parent.filtered.recent).contains(&"r-unlabeled"));
        assert!(!q_ids(&snap_parent.filtered.standalone_queued).contains(&"f-labeled"));
    }

    #[test]
    fn test_render_short_output_summary_counts_priority_alignment_and_relay_args() {
        use RunStatus::{Cancelled, Completed as Comp, Failed, Paused};
        let config = EffectiveConfig::default();
        let empty_blk = std::collections::HashMap::new();

        let idle_out = render_short_output("web-ui", &[], &[], &[], &config, &empty_blk, 100);
        assert_eq!(console::strip_ansi_codes(&idle_out), "web-ui (idle)\n");

        let mut att_err = q_task(
            "f1",
            None,
            Some("p1"),
            true,
            Some("Base ref 'origin/typo' missing"),
        );
        att_err.prompt = "Follow-up task prompt".to_string();
        let rec_f = [r_view("p1", "syrah", Comp, true, vec![att_err])];
        let f_only = console::strip_ansi_codes(&render_short_output(
            "web-ui",
            &[],
            &[],
            &rec_f,
            &config,
            &empty_blk,
            100,
        ))
        .into_owned();
        assert!(f_only.starts_with("web-ui (⚠️ 1)\n"));
        assert!(f_only.contains("    ↳ ⚠️ follow-up (needs fix)  \"Follow-up task prompt\""));
        assert!(f_only.contains("      ↳ Base ref 'origin/typo' missing"));

        let mut active_work = sample_active_view("20261208-0100-work", "merlot", Some("🤖"));
        active_work.receipt.title = Some("Add unit tests".to_string());
        let mut active_wait = sample_active_view("20261208-0200-wait", "pinot", Some("💬"));
        active_wait.receipt.title = Some("Confirm migration".to_string());
        let mut active_block = sample_active_view("20261208-0300-block", "syrah", Some("❓"));
        active_block.attached = true;
        active_block.receipt.model = Some("opus".to_string());
        active_block.receipt.title = Some("Implement OAuth2 PKCE".to_string());

        let queued = vec![
            q_task("q-held", Some("feat/auth-step-3"), None, true, None),
            q_task("q-ready1", Some("feat/auth-step-2"), None, false, None),
            q_task(
                "q-err",
                Some("feat/bad-base"),
                None,
                true,
                Some("Base ref 'origin/typo' missing"),
            ),
            q_task("20261208-0403-c9d0", None, None, false, None),
        ];

        let mut r_unread_comp = r_view("r5", "gamay", Comp, false, vec![]);
        r_unread_comp.receipt.end_sha =
            Some("2222222222222222222222222222222222222222".to_string());
        let recent = vec![
            r_unread_comp,
            r_view("r4", "cabernet", Comp, true, vec![]),
            r_view("r3", "chenin", Failed, false, vec![]),
            r_view("r2", "malbec", Cancelled, true, vec![]),
            r_view("r1", "chardonnay", Paused, true, vec![]),
        ];

        let act = [active_work, active_wait, active_block];
        let rendered =
            render_short_output("web-ui", &act, &queued, &recent, &config, &empty_blk, 100);
        let plain = console::strip_ansi_codes(&rendered);
        let lines: Vec<&str> = plain.lines().collect();

        assert_eq!(
            lines[0],
            "web-ui (❓ 1  💬 1  🤖 1  ⚠️ 1  • 2  ⏸ 2  ✨ 2  ✖ 1)"
        );
        assert!(!plain.contains("20261208-0300-block") && !plain.contains("20261208-0403-c9d0"));
        assert!(
            plain.contains("(auto #c9d0)")
                && plain.contains("    ↳ Base ref 'origin/typo' missing")
        );

        let main_rows: Vec<&str> = lines[1..]
            .iter()
            .copied()
            .filter(|l| !l.starts_with("    ↳"))
            .collect();
        assert_eq!(main_rows.len(), 12);

        let expected = [
            ("syrah", "feat/syrah", "running"),
            ("pinot", "feat/pinot", "running"),
            ("merlot", "feat/merlot", "running"),
            ("-", "feat/bad-base", "needs fix"),
            ("-", "feat/auth-step-2", "queued"),
            ("-", "(auto #c9d0)", "queued"),
            ("-", "feat/auth-step-3", "held"),
            ("gamay", "feat/gamay", "completed"),
            ("cabernet", "feat/cabernet", "completed"),
            ("chenin", "feat/chenin", "failed"),
            ("malbec", "feat/malbec", "cancelled"),
            ("chardonnay", "feat/chardonnay", "paused"),
        ];
        let mut expected_cols: Option<(usize, usize, usize, usize)> = None;
        for (row, (cep, branch, status)) in main_rows.iter().zip(expected) {
            let cep_b = row.find(cep).unwrap();
            let br_b = cep_b + cep.len() + row[cep_b + cep.len()..].find(branch).unwrap();
            let st_b = br_b + branch.len() + row[br_b + branch.len()..].find(status).unwrap();
            let qt_b = st_b + status.len() + row[st_b + status.len()..].find('"').unwrap();
            let cols = (
                console::measure_text_width(&row[..cep_b]),
                console::measure_text_width(&row[..br_b]),
                console::measure_text_width(&row[..st_b]),
                console::measure_text_width(&row[..qt_b]),
            );
            assert_eq!(cols, *expected_cols.get_or_insert(cols), "row: {row:?}");
        }

        let relay_args = args_with(|a| {
            a.watch = true;
            a.watch_interval = Some(5);
            a.status = vec![StatusFilter::Blocked, StatusFilter::Failed];
            a.attention = true;
            a.unread = true;
            a.short = true;
            a.limit = 15;
            a.filter = vec!["feature:auth".to_string()];
            a.parcelle = Some("devbox/web-ui".to_string());
        });
        let (fwd_tty, alloc_tty) = build_forwarded_list_args(&relay_args, true);
        let exp_fwd = [
            "list",
            "--watch",
            "--attention",
            "--unread",
            "--short",
            "--watch-interval",
            "5",
            "--status",
            "blocked,failed",
            "--limit",
            "15",
            "--filter",
            "feature:auth",
        ];
        assert!(alloc_tty && fwd_tty == exp_fwd);
        assert!(!build_forwarded_list_args(&relay_args, false).1);
        let int_args = args_with(|a| {
            a.watch_interval = Some(3);
            a.all = true;
        });
        let (fwd_int, alloc_int) = build_forwarded_list_args(&int_args, true);
        assert!(alloc_int && fwd_int == ["list", "--watch-interval", "3", "--all"]);
        assert!(!build_forwarded_list_args(&args_with(|a| a.short = true), true).1);
    }
}
