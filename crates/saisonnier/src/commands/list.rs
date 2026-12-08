use crate::{
    commands::{
        is_same_session_continuation, reconcile_running_receipts, resolve_filtered_targets,
        resolve_same_session_parent, tick, ExecutionContext, TargetScope,
    },
    config::EffectiveConfig,
    parcelle,
    store::{
        first_line_preview, format_duration, format_labels_display, now_unix_secs,
        parse_label_filters, short_sha, LabelFilter, Labels, QueuedTask, RunReceipt, RunStatus,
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
    if let Some(title) = title {
        let sanitized = sanitize_single_line_preview(title);
        if !sanitized.is_empty() {
            return sanitized;
        }
    }
    for line in prompt.lines() {
        let sanitized = sanitize_single_line_preview(line);
        if !sanitized.is_empty() {
            return sanitized;
        }
    }
    String::new()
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
    let char_count = clean_id.chars().count();
    let suffix: String = clean_id
        .chars()
        .skip(char_count.saturating_sub(4))
        .collect();
    if suffix.is_empty() {
        "(auto)".to_string()
    } else {
        format!("(auto #{suffix})")
    }
}

/// Build the remote `saisonnier list` argument vector and determine whether to allocate an SSH TTY.
pub fn build_forwarded_list_args(args: &ListArgs, stdout_is_tty: bool) -> (Vec<String>, bool) {
    let mut forwarded = vec!["list".to_string()];
    if args.json {
        forwarded.push("--json".to_string());
    }
    if args.watch {
        forwarded.push("--watch".to_string());
    }
    if let Some(interval) = args.watch_interval {
        forwarded.push("--watch-interval".to_string());
        forwarded.push(interval.to_string());
    }
    if !args.status.is_empty() {
        let joined = args
            .status
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join(",");
        forwarded.push("--status".to_string());
        forwarded.push(joined);
    }
    if args.attention {
        forwarded.push("--attention".to_string());
    }
    if args.unread {
        forwarded.push("--unread".to_string());
    }
    if args.short {
        forwarded.push("--short".to_string());
    }
    if args.all {
        forwarded.push("--all".to_string());
    } else {
        forwarded.push("--limit".to_string());
        forwarded.push(args.limit.to_string());
    }
    for filter in &args.filter {
        forwarded.push("--filter".to_string());
        forwarded.push(filter.clone());
    }
    if args.held {
        forwarded.push("--held".to_string());
    }
    if args.ready {
        forwarded.push("--ready".to_string());
    }
    let allocate_tty = args.is_watching() && stdout_is_tty;
    (forwarded, allocate_tty)
}

fn format_watch_command_label(args: &ListArgs) -> String {
    let mut label = String::from("saisonnier list");
    if args.short {
        label.push_str(" --short");
    }
    if args.attention {
        label.push_str(" --attention");
    }
    if args.unread {
        label.push_str(" --unread");
    }
    if !args.status.is_empty() {
        let joined = args
            .status
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join(",");
        label.push_str(" --status ");
        label.push_str(&joined);
    }
    if args.held {
        label.push_str(" --held");
    }
    if args.ready {
        label.push_str(" --ready");
    }
    if args.all {
        label.push_str(" --all");
    } else if args.limit != 20 {
        label.push_str(&format!(" --limit {}", args.limit));
    }
    for filter in &args.filter {
        label.push_str(" --filter ");
        label.push_str(filter);
    }
    label
}

#[derive(Args, Debug, Clone)]
pub struct ListArgs {
    /// Output machine-readable JSON
    #[arg(long = "json")]
    pub json: bool,

    /// Continuously refresh the output in-place until Ctrl+C
    #[arg(short = 'w', long = "watch", conflicts_with = "json")]
    pub watch: bool,

    /// Refresh interval in seconds for --watch (default: 10, implies --watch)
    #[arg(
        long = "watch-interval",
        value_name = "SECS",
        value_parser = clap::value_parser!(u64).range(1..),
        conflicts_with = "json"
    )]
    pub watch_interval: Option<u64>,

    /// Filter displayed items by status (comma-separated or repeated)
    #[arg(
        long = "status",
        value_name = "STATUS",
        value_delimiter = ',',
        ignore_case = true
    )]
    pub status: Vec<StatusFilter>,

    /// Show only items that need user attention or action
    #[arg(long = "attention", visible_alias = "needs-attention")]
    pub attention: bool,

    /// Show only finished runs marked unread
    #[arg(short = 'u', long = "unread")]
    pub unread: bool,

    /// Compact summary view
    #[arg(short = 's', long = "short", conflicts_with = "json")]
    pub short: bool,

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
    #[arg(
        long = "held",
        conflicts_with_all = ["ready", "status", "attention", "unread"]
    )]
    pub held: bool,

    /// Show only queued tasks that are ready to run (not on hold)
    #[arg(
        long = "ready",
        conflicts_with_all = ["held", "status", "attention", "unread"]
    )]
    pub ready: bool,

    /// Target local or remote parcelle configured in parcelles.toml or [parcelle.<name>]
    #[arg(short = 'P', long = "parcelle")]
    pub parcelle: Option<String>,
}

impl Default for ListArgs {
    fn default() -> Self {
        Self {
            json: false,
            watch: false,
            watch_interval: None,
            status: Vec::new(),
            attention: false,
            unread: false,
            short: false,
            limit: 20,
            all: false,
            filter: Vec::new(),
            held: false,
            ready: false,
            parcelle: None,
        }
    }
}

impl ListArgs {
    pub fn is_watching(&self) -> bool {
        self.watch || self.watch_interval.is_some()
    }

    pub fn effective_watch_interval_secs(&self) -> u64 {
        self.watch_interval.unwrap_or(10).max(1)
    }

    pub fn has_status_or_attention_filters(&self) -> bool {
        !self.status.is_empty() || self.attention || self.unread
    }

    pub fn validate(&self) -> Result<()> {
        if self.json && self.watch {
            anyhow::bail!("'--watch' cannot be used with '--json'");
        }
        if self.json && self.watch_interval.is_some() {
            anyhow::bail!("'--watch-interval' cannot be used with '--json'");
        }
        if self.json && self.short {
            anyhow::bail!("'--short' cannot be used with '--json'");
        }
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

#[derive(Debug, Serialize)]
pub struct ActiveRunView {
    #[serde(flatten)]
    pub receipt: RunReceipt,
    pub marker: Option<String>,
    pub elapsed_secs: Option<u64>,
    pub attached: bool,
    pub pending_tasks: Vec<QueuedTask>,
}

#[derive(Debug, Serialize)]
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
        label_filters,
    )?;
    let queued = resolved.tasks;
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
    let blocked_reasons: std::collections::HashMap<String, String> = queued
        .iter()
        .filter_map(|task| {
            tick::describe_task_branch_collision(ctx, task, &worktrees)
                .map(|reason| (task.task_id.clone(), reason))
        })
        .collect();

    let filtered = filter_and_limit_list_views(queued, active, recent, args, &blocked_reasons);
    Ok(ListSnapshot {
        filtered,
        blocked_reasons,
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
    now: u64,
) -> String {
    if standalone_queued.is_empty() && active.is_empty() && recent.is_empty() {
        return "No queued tasks, active saisonniers, or past runs.\n".to_string();
    }

    let mut out = String::new();
    let mut printed_section = false;

    if !active.is_empty() {
        out.push_str(&color_str("Active saisonniers:", "bold"));
        out.push('\n');
        for item in active {
            out.push_str(&format_active_run_lines(item));
            out.push('\n');
        }
        printed_section = true;
    }

    if !standalone_queued.is_empty() {
        if printed_section {
            out.push('\n');
        }
        out.push_str(&color_str("Queued tasks:", "bold"));
        out.push('\n');
        for task in standalone_queued {
            let blocked = blocked_reasons.get(&task.task_id).map(String::as_str);
            out.push_str(&format_queued_task_line_with_blocked(task, config, blocked));
            out.push('\n');
        }
        printed_section = true;
    }

    if !recent.is_empty() {
        if printed_section {
            out.push('\n');
        }
        out.push_str(&color_str("Recent runs:", "bold"));
        out.push('\n');
        for item in recent {
            out.push_str(&format_recent_run_lines_with_blocked(
                item,
                now,
                blocked_reasons,
            ));
            out.push('\n');
        }
    }

    out
}

struct ShortCell {
    plain_width: usize,
    colored: String,
}

impl ShortCell {
    fn new(plain: &str, color: Option<&str>) -> Self {
        let plain_width = console::measure_text_width(plain);
        let colored = match color {
            Some(c) if !plain.is_empty() => color_str(plain, c),
            _ => plain.to_string(),
        };
        Self {
            plain_width,
            colored,
        }
    }

    fn from_precolored(plain: &str, colored: String) -> Self {
        Self {
            plain_width: console::measure_text_width(plain),
            colored,
        }
    }
}

fn pad_cell_right(cell: &ShortCell, target_width: usize) -> String {
    let pad = target_width.saturating_sub(cell.plain_width);
    if pad == 0 {
        cell.colored.clone()
    } else {
        format!("{}{}", cell.colored, " ".repeat(pad))
    }
}

struct ShortRow {
    icon: ShortCell,
    cep: ShortCell,
    branch: ShortCell,
    status: ShortCell,
    detail: ShortCell,
    preview: ShortCell,
    tail: ShortCell,
    sub_rows: Vec<String>,
}

fn format_short_attached_followup_line(task: &QueuedTask, blocked_reason: Option<&str>) -> String {
    let last_error = task
        .last_error
        .as_deref()
        .map(sanitize_single_line_preview)
        .filter(|s| !s.is_empty());
    let blocked = if task.hold {
        None
    } else {
        blocked_reason
            .map(sanitize_single_line_preview)
            .filter(|s| !s.is_empty())
    };
    let (badge, status_label) = if last_error.is_some() {
        (
            color_str(AGENT_WARNING_SYMBOL, "orange"),
            color_str("needs fix", "orange"),
        )
    } else if blocked.is_some() {
        (
            color_str(AGENT_WARNING_SYMBOL, "orange"),
            color_str("blocked", "orange"),
        )
    } else if task.hold {
        (color_str("⏸", "yellow"), color_str("held", "yellow"))
    } else {
        ("•".to_string(), "queued".to_string())
    };
    let preview_raw = resolve_task_preview_source(task.title.as_deref(), &task.prompt);
    let preview = middle_ellipsis_preview(&preview_raw, SHORT_PREVIEW_MAX_WIDTH);
    let mut out = format!(
        "    ↳ {} follow-up ({})  {}",
        badge,
        status_label,
        color_str(&format!("\"{}\"", preview), "grey"),
    );
    if let Some(err) = last_error {
        out.push_str(&format!(
            "\n      {}",
            color_str(&format!("↳ {}", err), "red")
        ));
    } else if let Some(reason) = blocked {
        out.push_str(&format!(
            "\n      {}",
            color_str(&format!("↳ waiting: {}", reason), "orange")
        ));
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
    match resolved_model.as_deref() {
        Some(model) => format!("{}:{}", profile, model),
        None => profile.to_string(),
    }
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
    active_indices.sort_by(|&a, &b| {
        marker_attention_priority(active[a].marker.as_deref())
            .cmp(&marker_attention_priority(active[b].marker.as_deref()))
            .then_with(|| active[b].receipt.run_id.cmp(&active[a].receipt.run_id))
    });

    let mut queued_indices: Vec<usize> = (0..standalone_queued.len()).collect();
    queued_indices.sort_by_key(|&idx| {
        let task = &standalone_queued[idx];
        let blocked = blocked_reasons.get(&task.task_id).map(String::as_str);
        if queued_needs_attention(task.hold, task.last_error.as_deref(), blocked) {
            0u8
        } else if !task.hold {
            1u8
        } else {
            2u8
        }
    });

    let mut blocked_count = 0usize;
    let mut waiting_count = 0usize;
    let mut working_count = 0usize;
    let mut warning_count = 0usize;
    let mut queued_count = 0usize;
    let mut held_count = 0usize;
    let mut unread_count = 0usize;
    let mut failed_count = 0usize;

    for item in active {
        match resolve_active_marker(item.marker.as_deref()) {
            AgentMarker::Blocked => blocked_count += 1,
            AgentMarker::Waiting => waiting_count += 1,
            AgentMarker::Working => working_count += 1,
            AgentMarker::Warning | AgentMarker::Custom(_) => warning_count += 1,
        }
        for task in &item.pending_tasks {
            if queued_needs_attention(task.hold, task.last_error.as_deref(), None) {
                warning_count += 1;
            }
        }
    }

    for task in standalone_queued {
        let blocked = blocked_reasons.get(&task.task_id).map(String::as_str);
        if queued_needs_attention(task.hold, task.last_error.as_deref(), blocked) {
            warning_count += 1;
        } else if task.hold {
            held_count += 1;
        } else {
            queued_count += 1;
        }
    }

    for item in recent {
        if !item.receipt.seen {
            unread_count += 1;
        }
        match item.receipt.status {
            RunStatus::Dirty | RunStatus::Crashed => warning_count += 1,
            RunStatus::Paused => held_count += 1,
            RunStatus::Failed => failed_count += 1,
            RunStatus::Running
            | RunStatus::Completed
            | RunStatus::NoChanges
            | RunStatus::Cancelled => {}
        }
        for task in &item.pending_tasks {
            let blocked = blocked_reasons.get(&task.task_id).map(String::as_str);
            if queued_needs_attention(task.hold, task.last_error.as_deref(), blocked) {
                warning_count += 1;
            }
        }
    }

    let mut summary_parts = Vec::new();
    if blocked_count > 0 {
        summary_parts.push(format!("{AGENT_BLOCKED_SYMBOL} {blocked_count}"));
    }
    if waiting_count > 0 {
        summary_parts.push(format!("{AGENT_WAITING_SYMBOL} {waiting_count}"));
    }
    if working_count > 0 {
        summary_parts.push(format!("{AGENT_WORKING_SYMBOL} {working_count}"));
    }
    if warning_count > 0 {
        summary_parts.push(format!(
            "{} {warning_count}",
            color_str(AGENT_WARNING_SYMBOL, "orange")
        ));
    }
    if queued_count > 0 {
        summary_parts.push(format!("• {queued_count}"));
    }
    if held_count > 0 {
        summary_parts.push(format!("{} {held_count}", color_str("⏸", "yellow")));
    }
    if unread_count > 0 {
        summary_parts.push(format!("{RUN_UNREAD_SYMBOL} {unread_count}"));
    }
    if failed_count > 0 {
        summary_parts.push(format!("{} {failed_count}", color_str("✖", "red")));
    }

    let summary_label = if summary_parts.is_empty() {
        color_str("idle", "grey")
    } else {
        summary_parts.join("  ")
    };
    let clean_repo = sanitize_single_line_preview(repo_name);
    let mut out = format!("{} ({})\n", color_str(&clean_repo, "bold"), summary_label);

    let mut rows: Vec<ShortRow> =
        Vec::with_capacity(active.len() + standalone_queued.len() + recent.len());

    for idx in active_indices {
        let item = &active[idx];
        let r = &item.receipt;
        let marker_str = item
            .marker
            .as_deref()
            .map(sanitize_single_line_preview)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| AGENT_WORKING_SYMBOL.to_string());
        let icon = ShortCell::new(&marker_str, None);
        let cep = ShortCell::new(&sanitize_single_line_preview(&r.cep), Some("green"));
        let branch = ShortCell::new(&sanitize_single_line_preview(&r.branch), None);
        let status = ShortCell::new("running", Some(r.status.color()));
        let profile_label = match r.model.as_deref() {
            Some(model) => format!("{}:{}", r.profile, model),
            None => r.profile.clone(),
        };
        let detail = ShortCell::new(
            &format!("[{}]", sanitize_single_line_preview(&profile_label)),
            None,
        );
        let preview_text = r
            .display_title_or_prompt_preview(SHORT_PREVIEW_MAX_WIDTH)
            .map(|p| format!("\"{p}\""))
            .unwrap_or_default();
        let preview = ShortCell::new(&preview_text, Some("grey"));
        let elapsed = item
            .elapsed_secs
            .map(format_duration)
            .unwrap_or_else(|| "-".to_string());
        let tail = if item.attached {
            ShortCell::from_precolored(
                &format!("👀 {elapsed}"),
                format!(
                    "{} {}",
                    color_str("👀", "cyan"),
                    color_str(&elapsed, "grey")
                ),
            )
        } else {
            ShortCell::new(&elapsed, Some("grey"))
        };
        let sub_rows = item
            .pending_tasks
            .iter()
            .map(|t| format_short_attached_followup_line(t, None))
            .collect();
        rows.push(ShortRow {
            icon,
            cep,
            branch,
            status,
            detail,
            preview,
            tail,
            sub_rows,
        });
    }

    for idx in queued_indices {
        let task = &standalone_queued[idx];
        let last_error = task
            .last_error
            .as_deref()
            .map(sanitize_single_line_preview)
            .filter(|s| !s.is_empty());
        let blocked = if task.hold {
            None
        } else {
            blocked_reasons
                .get(&task.task_id)
                .map(|s| sanitize_single_line_preview(s))
                .filter(|s| !s.is_empty())
        };
        let (icon, status) = if last_error.is_some() {
            (
                ShortCell::new(AGENT_WARNING_SYMBOL, Some("orange")),
                ShortCell::new("needs fix", Some("orange")),
            )
        } else if blocked.is_some() {
            (
                ShortCell::new(AGENT_WARNING_SYMBOL, Some("orange")),
                ShortCell::new("blocked", Some("orange")),
            )
        } else if task.hold {
            (
                ShortCell::new("⏸", Some("yellow")),
                ShortCell::new("held", Some("yellow")),
            )
        } else {
            (ShortCell::new("•", None), ShortCell::new("queued", None))
        };
        let cep = ShortCell::new("-", Some("grey"));
        let branch_str = format_short_task_branch(task.branch.as_deref(), &task.task_id);
        let branch = ShortCell::new(&branch_str, Some("yellow"));
        let profile_label = resolve_task_profile_label(task, config);
        let detail = ShortCell::new(
            &format!("[{}]", sanitize_single_line_preview(&profile_label)),
            None,
        );
        let preview_raw = resolve_task_preview_source(task.title.as_deref(), &task.prompt);
        let preview_text = if preview_raw.is_empty() {
            String::new()
        } else {
            format!(
                "\"{}\"",
                middle_ellipsis_preview(&preview_raw, SHORT_PREVIEW_MAX_WIDTH)
            )
        };
        let preview = ShortCell::new(&preview_text, Some("grey"));
        let tail = ShortCell::new("", None);
        let mut sub_rows = Vec::new();
        if let Some(err) = last_error {
            sub_rows.push(format!("    {}", color_str(&format!("↳ {}", err), "red")));
        } else if let Some(reason) = blocked {
            sub_rows.push(format!(
                "    {}",
                color_str(&format!("↳ waiting: {}", reason), "orange")
            ));
        }
        rows.push(ShortRow {
            icon,
            cep,
            branch,
            status,
            detail,
            preview,
            tail,
            sub_rows,
        });
    }

    for item in recent {
        let r = &item.receipt;
        let badge_plain = r.status.badge();
        let badge_colored = color_str(badge_plain, r.status.color());
        let icon = if !r.seen {
            ShortCell::from_precolored(
                &format!("{RUN_UNREAD_SYMBOL} {badge_plain}"),
                format!("{RUN_UNREAD_SYMBOL} {badge_colored}"),
            )
        } else {
            ShortCell::from_precolored(badge_plain, badge_colored)
        };
        let cep = ShortCell::new(&sanitize_single_line_preview(&r.cep), Some("green"));
        let branch = ShortCell::new(&sanitize_single_line_preview(&r.branch), None);
        let status = ShortCell::new(r.status.as_str(), Some(r.status.color()));
        let detail = ShortCell::new(&format!("({})", format_commit_state(r)), None);
        let preview_text = r
            .display_title_or_prompt_preview(SHORT_PREVIEW_MAX_WIDTH)
            .map(|p| format!("\"{p}\""))
            .unwrap_or_default();
        let preview = ShortCell::new(&preview_text, Some("grey"));
        let duration = r.duration_label(now);
        let tail = ShortCell::new(&duration, Some("grey"));
        let sub_rows = item
            .pending_tasks
            .iter()
            .map(|t| {
                let blocked = blocked_reasons.get(&t.task_id).map(String::as_str);
                format_short_attached_followup_line(t, blocked)
            })
            .collect();
        rows.push(ShortRow {
            icon,
            cep,
            branch,
            status,
            detail,
            preview,
            tail,
            sub_rows,
        });
    }

    let icon_w = rows.iter().map(|r| r.icon.plain_width).max().unwrap_or(0);
    let cep_w = rows.iter().map(|r| r.cep.plain_width).max().unwrap_or(0);
    let branch_w = rows.iter().map(|r| r.branch.plain_width).max().unwrap_or(0);
    let status_w = rows.iter().map(|r| r.status.plain_width).max().unwrap_or(0);
    let detail_w = rows.iter().map(|r| r.detail.plain_width).max().unwrap_or(0);
    let preview_w = rows
        .iter()
        .map(|r| r.preview.plain_width)
        .max()
        .unwrap_or(0);

    for row in &rows {
        let has_tail = row.tail.plain_width > 0;
        let has_preview = row.preview.plain_width > 0;
        let icon_col = pad_cell_right(&row.icon, icon_w);
        let cep_col = pad_cell_right(&row.cep, cep_w);
        let branch_col = pad_cell_right(&row.branch, branch_w);
        let status_col = pad_cell_right(&row.status, status_w);
        let detail_col = if has_preview || has_tail {
            pad_cell_right(&row.detail, detail_w)
        } else {
            row.detail.colored.clone()
        };
        let mut line = format!("  {icon_col} {cep_col}  {branch_col}  {status_col}  {detail_col}");
        if has_preview || has_tail {
            let preview_col = if has_tail {
                pad_cell_right(&row.preview, preview_w)
            } else {
                row.preview.colored.clone()
            };
            line.push_str("  ");
            line.push_str(&preview_col);
        }
        if has_tail {
            line.push_str("  ");
            line.push_str(&row.tail.colored);
        }
        out.push_str(&line);
        out.push('\n');
        for sub in &row.sub_rows {
            out.push_str(sub);
            out.push('\n');
        }
    }

    out
}

struct FilteredListViews {
    queued_for_json: Vec<QueuedTask>,
    standalone_queued: Vec<QueuedTask>,
    active: Vec<ActiveRunView>,
    recent: Vec<RecentRunView>,
}

fn active_run_matches_filters(item: &ActiveRunView, args: &ListArgs) -> bool {
    if args.unread {
        return false;
    }
    if args.attention {
        let self_attention = active_needs_attention(item.marker.as_deref());
        let followup_attention = item
            .pending_tasks
            .iter()
            .any(|t| queued_needs_attention(t.hold, t.last_error.as_deref(), None));
        if !self_attention && !followup_attention {
            return false;
        }
    }
    args.status.is_empty()
        || args.status.iter().any(|f| {
            f.matches_active(item.marker.as_deref())
                || item.pending_tasks.iter().any(|t| f.matches_queued(t))
        })
}

fn recent_run_matches_filters(
    item: &RecentRunView,
    args: &ListArgs,
    blocked_reasons: &std::collections::HashMap<String, String>,
) -> bool {
    if args.unread && item.receipt.seen {
        return false;
    }
    if args.attention {
        let self_attention = stopped_needs_attention(item.receipt.status, item.receipt.seen);
        let followup_attention = item.pending_tasks.iter().any(|t| {
            let blocked = blocked_reasons.get(&t.task_id).map(String::as_str);
            queued_needs_attention(t.hold, t.last_error.as_deref(), blocked)
        });
        if !self_attention && !followup_attention {
            return false;
        }
    }
    args.status.is_empty()
        || args.status.iter().any(|f| {
            f.matches_stopped(item.receipt.status)
                || item.pending_tasks.iter().any(|t| f.matches_queued(t))
        })
}

fn queued_task_matches_filters(
    task: &QueuedTask,
    args: &ListArgs,
    blocked_reasons: &std::collections::HashMap<String, String>,
) -> bool {
    if args.unread {
        return false;
    }
    if args.attention {
        let blocked = blocked_reasons.get(&task.task_id).map(String::as_str);
        if !queued_needs_attention(task.hold, task.last_error.as_deref(), blocked) {
            return false;
        }
    }
    args.status.is_empty() || args.status.iter().any(|f| f.matches_queued(task))
}

fn filter_and_limit_list_views(
    queued: Vec<QueuedTask>,
    mut active: Vec<ActiveRunView>,
    mut recent: Vec<RecentRunView>,
    args: &ListArgs,
    blocked_reasons: &std::collections::HashMap<String, String>,
) -> FilteredListViews {
    if args.has_status_or_attention_filters() {
        active.retain(|item| active_run_matches_filters(item, args));
        recent.retain(|item| recent_run_matches_filters(item, args, blocked_reasons));
    }

    if !args.all {
        truncate_recent_runs(&mut recent, args.limit);
    }

    let standalone_queued: Vec<QueuedTask> = filter_standalone_queued(&queued, &active, &recent)
        .into_iter()
        .filter(|task| queued_task_matches_filters(task, args, blocked_reasons))
        .cloned()
        .collect();

    let queued_for_json = if args.has_status_or_attention_filters() {
        queued
            .iter()
            .filter(|task| queued_task_matches_filters(task, args, blocked_reasons))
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

fn truncate_recent_runs(recent: &mut Vec<RecentRunView>, limit: usize) {
    if recent.len() <= limit {
        return;
    }
    if limit == 0 {
        recent.clear();
        return;
    }
    let pinned_count = recent
        .iter()
        .filter(|r| !r.pending_tasks.is_empty())
        .count();
    let mut unpinned_budget = limit.saturating_sub(pinned_count);
    recent.retain(|r| {
        if !r.pending_tasks.is_empty() {
            true
        } else if unpinned_budget > 0 {
            unpinned_budget -= 1;
            true
        } else {
            false
        }
    });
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
    let marker = item.marker.as_deref().unwrap_or(AGENT_WORKING_SYMBOL);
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

fn format_recent_run_lines_with_blocked(
    item: &RecentRunView,
    now: u64,
    blocked_reasons: &std::collections::HashMap<String, String>,
) -> String {
    let r = &item.receipt;
    let unread = if !r.seen {
        format!("{} ", RUN_UNREAD_SYMBOL)
    } else {
        "  ".to_string()
    };
    let badge = color_str(r.status.badge(), r.status.color());
    let status_label = color_str(&format!("{:<10}", r.status.as_str()), r.status.color());
    let commit_state = format_commit_state(r);
    let turns_suffix = format_turns_suffix(r);
    let labels_suffix = format_labels_suffix(&r.labels);
    let duration = r.duration_label(now);
    let mut out = format!(
        "  {}{} {}  {}  {}  {}  ({}){}{}  {}",
        unread,
        badge,
        color_str(&r.run_id, "cyan"),
        status_label,
        color_str(&r.cep, "green"),
        r.branch,
        commit_state,
        turns_suffix,
        labels_suffix,
        color_str(&duration, "grey"),
    );
    for task in &item.pending_tasks {
        let blocked = blocked_reasons.get(&task.task_id).map(String::as_str);
        out.push('\n');
        out.push_str(&format_attached_followup_line(task, blocked));
    }
    out
}

fn format_attached_followup_line(task: &QueuedTask, blocked_reason: Option<&str>) -> String {
    let last_error = task
        .last_error
        .as_deref()
        .map(sanitize_single_line_preview)
        .filter(|s| !s.is_empty());
    let badge = if last_error.is_some() {
        color_str("⚠ [needs fix]", "orange")
    } else if task.hold {
        color_str("⏸", "yellow")
    } else {
        "•".to_string()
    };
    let status_label = if task.hold {
        format!("queued follow-up  {}", color_str("(on hold)", "yellow"))
    } else {
        "queued follow-up".to_string()
    };
    let preview_source = resolve_task_preview_source(task.title.as_deref(), &task.prompt);
    let preview = first_line_preview(&preview_source, 60);
    let mut out = format!(
        "    ↳ {} {}  {}  {}",
        badge,
        color_str(&task.task_id, "cyan"),
        status_label,
        color_str(&format!("\"{}\"", preview), "grey"),
    );
    if let Some(err) = last_error {
        out.push_str(&format!(
            "\n      {}",
            color_str(&format!("↳ {}", err), "red")
        ));
    } else if !task.hold {
        if let Some(reason) = blocked_reason
            .map(sanitize_single_line_preview)
            .filter(|s| !s.is_empty())
        {
            out.push_str(&format!(
                "\n      {}",
                color_str(&format!("↳ waiting: {}", reason), "orange")
            ));
        }
    }
    out
}

#[cfg(test)]
fn format_queued_task_line(task: &QueuedTask, config: &EffectiveConfig) -> String {
    format_queued_task_line_with_blocked(task, config, None)
}

fn format_queued_task_line_with_blocked(
    task: &QueuedTask,
    config: &EffectiveConfig,
    blocked_reason: Option<&str>,
) -> String {
    let branch_clean = task
        .branch
        .as_deref()
        .map(sanitize_single_line_preview)
        .filter(|s| !s.is_empty());
    let branch = branch_clean.as_deref().unwrap_or("(auto)");
    let profile_label = resolve_task_profile_label(task, config);
    let last_error = task
        .last_error
        .as_deref()
        .map(sanitize_single_line_preview)
        .filter(|s| !s.is_empty());
    let badge = if last_error.is_some() {
        color_str("⚠ [needs fix]", "orange")
    } else if task.hold {
        color_str("⏸", "yellow")
    } else {
        "•".to_string()
    };
    let hold_suffix = if task.hold {
        format!("  {}", color_str("(on hold)", "yellow"))
    } else {
        String::new()
    };
    let labels_suffix = format_labels_suffix(&task.labels);
    let preview_source = resolve_task_preview_source(task.title.as_deref(), &task.prompt);
    let preview = first_line_preview(&preview_source, 60);
    let mut out = format!(
        "  {} {}  {}  [{}]{}{}  {}",
        badge,
        color_str(&task.task_id, "cyan"),
        color_str(branch, "yellow"),
        profile_label,
        hold_suffix,
        labels_suffix,
        color_str(&preview, "grey"),
    );
    if let Some(err) = last_error {
        out.push_str(&format!(
            "\n    {}",
            color_str(&format!("↳ {}", err), "red")
        ));
    } else if !task.hold {
        if let Some(reason) = blocked_reason
            .map(sanitize_single_line_preview)
            .filter(|s| !s.is_empty())
        {
            out.push_str(&format!(
                "\n    {}",
                color_str(&format!("↳ waiting: {}", reason), "orange")
            ));
        }
    }
    out
}

fn format_labels_suffix(labels: &Labels) -> String {
    if labels.is_empty() {
        String::new()
    } else {
        format!(
            "  [{}]",
            color_str(&format_labels_display(labels), "magenta")
        )
    }
}

fn format_commit_state(receipt: &RunReceipt) -> String {
    let start_short = short_sha(&receipt.start_sha);
    match receipt.end_sha.as_deref() {
        Some(end) if end != receipt.start_sha => {
            format!("{}..{}", start_short, short_sha(end))
        }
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
    }
}
