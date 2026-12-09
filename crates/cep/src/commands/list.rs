use crate::commands::ExecutionContext;
use anyhow::Result;
use clap::Args;
use cli_core::ui::{
    color_str, DIVERGED_SYMBOL, NEED_PULL_SYMBOL, NEED_PUSH_SYMBOL, UNKNOWN_UPSTREAM_SYMBOL,
    UPSTREAM_ONLY_SYMBOL, UP_TO_DATE_SYMBOL,
};
use console::{measure_text_width, pad_str, Alignment};
use git_core::{
    refs::collect_branches_status_for,
    worktree::{is_main_worktree_pooled, list_agent_markers, list_agent_pids, list_worktrees},
    SyncStatus, WorktreeHead,
};

#[derive(Args, Debug, Clone, Default)]
pub struct ListArgs {
    /// Target parcelle (by full name, repo short name, host key for the current repository, name prefix, local path, or '[user@]host:path')
    #[arg(short = 'P', long = "parcelle")]
    pub parcelle: Option<String>,
}

#[derive(Debug, Clone)]
pub struct WorktreeRowInput<'a> {
    pub is_current: bool,
    pub name: &'a str,
    pub head_sha: &'a str,
    pub branch: Option<&'a str>,
    pub sync_status: Option<SyncStatus>,
    pub is_detached: bool,
    pub is_main: bool,
    pub is_main_pooled: bool,
    pub locked: Option<&'a str>,
    pub marker: Option<&'a str>,
    pub attached: bool,
    pub has_active_run: bool,
    pub run_profile_label: Option<&'a str>,
    pub run_in_tmux: bool,
    pub run_duration_label: Option<&'a str>,
    pub path: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormattedWorktreeRow {
    pub current: String,
    pub name: String,
    pub head: String,
    pub claim: String,
    pub path: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WorktreeColumnWidths {
    pub name_width: usize,
    pub head_width: usize,
    pub claim_width: usize,
}

impl WorktreeColumnWidths {
    pub fn from_rows<'a, I>(rows: I) -> Self
    where
        I: IntoIterator<Item = &'a FormattedWorktreeRow>,
    {
        let mut widths = Self::default();
        for row in rows {
            widths.observe(row);
        }
        widths
    }

    pub fn observe(&mut self, row: &FormattedWorktreeRow) {
        self.name_width = self.name_width.max(measure_text_width(&row.name));
        self.head_width = self.head_width.max(measure_text_width(&row.head));
        self.claim_width = self.claim_width.max(measure_text_width(&row.claim));
    }
}

/// Convert a `SyncStatus` enum into its wire/JSON string representation.
pub fn sync_status_to_label(status: SyncStatus) -> &'static str {
    match status {
        SyncStatus::UpToDate => "up_to_date",
        SyncStatus::NeedPush => "need_push",
        SyncStatus::NeedPull => "need_pull",
        SyncStatus::Diverged => "diverged",
        SyncStatus::RemoteBranch => "remote_only",
        SyncStatus::NoRemote => "no_remote",
    }
}

/// Parse a wire/JSON sync status string into a `SyncStatus` enum.
pub fn sync_status_from_label(label: Option<&str>) -> Option<SyncStatus> {
    match label {
        Some("up_to_date") => Some(SyncStatus::UpToDate),
        Some("need_push") => Some(SyncStatus::NeedPush),
        Some("need_pull") => Some(SyncStatus::NeedPull),
        Some("diverged") => Some(SyncStatus::Diverged),
        Some("remote_only") => Some(SyncStatus::RemoteBranch),
        Some("no_remote") => Some(SyncStatus::NoRemote),
        _ => None,
    }
}

/// Format a single worktree row into colored terminal cells.
pub fn format_worktree_row(input: &WorktreeRowInput<'_>) -> FormattedWorktreeRow {
    let current = if input.is_current {
        color_str("@", "green")
    } else {
        " ".to_string()
    };

    let name = color_str(input.name, "cyan");

    let head = if let Some(branch) = input.branch {
        let sym = match input.sync_status {
            Some(SyncStatus::UpToDate) => color_str(UP_TO_DATE_SYMBOL.trim(), "green"),
            Some(SyncStatus::NeedPush) => color_str(NEED_PUSH_SYMBOL.trim(), "orange"),
            Some(SyncStatus::NeedPull) => color_str(NEED_PULL_SYMBOL.trim(), "orange"),
            Some(SyncStatus::Diverged) => color_str(DIVERGED_SYMBOL.trim(), "red"),
            Some(SyncStatus::RemoteBranch) => color_str(UPSTREAM_ONLY_SYMBOL.trim(), "green"),
            Some(SyncStatus::NoRemote) | None => color_str(UNKNOWN_UPSTREAM_SYMBOL.trim(), "red"),
        };
        format!("{} {}", color_str(branch, "bold"), sym)
    } else if input.is_detached {
        let short_sha = &input.head_sha[..input.head_sha.len().min(7)];
        color_str(&format!("(detached @ {})", short_sha), "grey")
    } else {
        color_str("(bare)", "grey")
    };

    let locked_badge = input.locked.map(|reason| {
        if reason.is_empty() || reason == "claimed" {
            color_str("🔒 claimed", "orange")
        } else {
            color_str(&format!("🔒 claimed ({})", reason), "orange")
        }
    });

    let mut claim = match (input.is_main, locked_badge) {
        (true, Some(badge)) => format!("{} {}", color_str("(main)", "grey"), badge),
        (true, None) if input.is_main_pooled => color_str("(main, pooled)", "grey"),
        (true, None) => color_str("(main)", "grey"),
        (false, Some(badge)) => badge,
        (false, None) => color_str("available", "green"),
    };

    if let Some(marker) = input.marker.filter(|m| !m.is_empty()) {
        claim = format!("{} {}", claim, marker);
    }

    if let Some(profile_label) = input.run_profile_label.filter(|s| !s.is_empty()) {
        claim = format!("{} [{}]", claim, profile_label);
    }

    if input.has_active_run {
        let attachment = if input.attached {
            color_str("👀 attached", "cyan")
        } else if input.run_in_tmux {
            color_str("tmux", "grey")
        } else {
            color_str("inline", "grey")
        };
        claim = format!("{} {}", claim, attachment);
        if let Some(duration) = input
            .run_duration_label
            .filter(|d| !d.is_empty() && *d != "-")
        {
            claim = format!("{} {}", claim, color_str(duration, "grey"));
        }
    } else if input.attached {
        claim = format!("{} {}", claim, color_str("👀 attached", "cyan"));
    }

    let path = color_str(input.path, "grey");

    FormattedWorktreeRow {
        current,
        name,
        head,
        claim,
        path,
    }
}

/// Format a padded worktree row line with the given leading `indent`.
pub fn format_worktree_row_line(
    row: &FormattedWorktreeRow,
    widths: &WorktreeColumnWidths,
    indent: &str,
) -> String {
    format!(
        "{}{} {}  {}  {}  {}",
        indent,
        row.current,
        pad_str(&row.name, widths.name_width, Alignment::Left, None),
        pad_str(&row.head, widths.head_width, Alignment::Left, None),
        pad_str(&row.claim, widths.claim_width, Alignment::Left, None),
        row.path,
    )
}

pub fn execute(ctx: &ExecutionContext) -> Result<()> {
    let worktrees = list_worktrees(&ctx.git)?;
    let checked_out_branches: Vec<&str> =
        worktrees.iter().filter_map(|wt| wt.branch_name()).collect();
    let branches_info =
        collect_branches_status_for(&ctx.git, "origin", &checked_out_branches).unwrap_or_default();
    let agent_markers = list_agent_markers(&ctx.git);
    let agent_pids = list_agent_pids(&ctx.git);
    let main_pooled = is_main_worktree_pooled(&ctx.git);

    let mut rows = Vec::with_capacity(worktrees.len());
    for wt in &worktrees {
        let (branch, is_detached) = match &wt.head {
            WorktreeHead::Branch(b) => (Some(b.as_str()), false),
            WorktreeHead::Detached => (None, true),
            WorktreeHead::Bare => (None, false),
        };
        let sync_status = branch.and_then(|b| branches_info.get(b).map(|info| info.status));
        let path_str = wt.path.display().to_string();
        let marker_display = agent_markers.get(&wt.short_name).map(|m| {
            if wt.locked.is_none() {
                if let Some(pid) = agent_pids.get(&wt.short_name) {
                    return format!("{} (pid {})", m, pid);
                }
            }
            m.clone()
        });
        let row = format_worktree_row(&WorktreeRowInput {
            is_current: wt.is_current,
            name: &wt.short_name,
            head_sha: &wt.head_sha,
            branch,
            sync_status,
            is_detached,
            is_main: wt.is_main,
            is_main_pooled: wt.is_main && main_pooled,
            locked: wt.locked.as_deref(),
            marker: marker_display.as_deref(),
            attached: false,
            has_active_run: false,
            run_profile_label: None,
            run_in_tmux: false,
            run_duration_label: None,
            path: &path_str,
        });
        rows.push(row);
    }

    let widths = WorktreeColumnWidths::from_rows(&rows);
    for row in &rows {
        println!("{}", format_worktree_row_line(row, &widths, ""));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_worktree_row_and_column_widths_align_across_rows() {
        let row1 = format_worktree_row(&WorktreeRowInput {
            is_current: true,
            name: "web-ui:main",
            head_sha: "1234567890",
            branch: Some("main"),
            sync_status: Some(SyncStatus::UpToDate),
            is_detached: false,
            is_main: true,
            is_main_pooled: false,
            locked: None,
            marker: None,
            attached: false,
            has_active_run: false,
            run_profile_label: None,
            run_in_tmux: false,
            run_duration_label: None,
            path: "/Users/dev/web-ui",
        });

        let row2 = format_worktree_row(&WorktreeRowInput {
            is_current: false,
            name: "devbox/api:merlot",
            head_sha: "abcdef1234",
            branch: Some("saisonnier/run-1"),
            sync_status: sync_status_from_label(Some(sync_status_to_label(SyncStatus::NeedPush))),
            is_detached: false,
            is_main: false,
            is_main_pooled: false,
            locked: Some("saisonnier:run-1"),
            marker: Some("🤖"),
            attached: true,
            has_active_run: true,
            run_profile_label: Some("pi:sonnet"),
            run_in_tmux: true,
            run_duration_label: Some("42s"),
            path: "/srv/worktrees/api/merlot",
        });

        let widths = WorktreeColumnWidths::from_rows([&row1, &row2]);
        assert!(widths.name_width >= "devbox/api:merlot".len());

        let line1 = format_worktree_row_line(&row1, &widths, "  ");
        let line2 = format_worktree_row_line(&row2, &widths, "  ");
        assert!(line1.starts_with("  "));
        assert!(line1.contains("web-ui:main"));
        assert!(line2.contains("devbox/api:merlot"));
        assert!(line2.contains("[pi:sonnet]"));
        assert!(line2.contains("👀 attached"));
        assert!(line2.contains("42s"));

        let locked_main_row = format_worktree_row(&WorktreeRowInput {
            is_current: true,
            name: "web-ui",
            head_sha: "1234567890",
            branch: Some("saisonnier/run-main"),
            sync_status: Some(SyncStatus::NoRemote),
            is_detached: false,
            is_main: true,
            is_main_pooled: true,
            locked: Some("saisonnier:run-main (saisonnier/run-main)"),
            marker: Some("🤖"),
            attached: false,
            has_active_run: false,
            run_profile_label: None,
            run_in_tmux: false,
            run_duration_label: None,
            path: "/Users/dev/web-ui",
        });
        assert!(locked_main_row.claim.contains("(main)"));
        assert!(locked_main_row
            .claim
            .contains("🔒 claimed (saisonnier:run-main (saisonnier/run-main))"));
        assert!(locked_main_row.claim.contains("🤖"));

        let pooled_main_row = format_worktree_row(&WorktreeRowInput {
            is_current: true,
            name: "web-ui",
            head_sha: "1234567890",
            branch: Some("main"),
            sync_status: Some(SyncStatus::UpToDate),
            is_detached: false,
            is_main: true,
            is_main_pooled: true,
            locked: None,
            marker: None,
            attached: false,
            has_active_run: false,
            run_profile_label: None,
            run_in_tmux: false,
            run_duration_label: None,
            path: "/Users/dev/web-ui",
        });
        assert!(pooled_main_row.claim.contains("(main, pooled)"));
    }
}
