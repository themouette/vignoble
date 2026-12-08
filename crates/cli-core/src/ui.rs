use console::Style;
use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::sync::OnceLock;
use termimad::{
    crossterm::style::Attribute, rgb, Alignment, CompoundStyle, LineStyle, MadSkin, StyledChar,
};

pub const UPSTREAM_ONLY_SYMBOL: &str = "* ";
pub const UP_TO_DATE_SYMBOL: &str = "✔ ";
pub const NEED_PUSH_SYMBOL: &str = "⬆ ";
pub const NEED_PULL_SYMBOL: &str = "⬇ ";
pub const DIVERGED_SYMBOL: &str = "⤮ ";
pub const UNKNOWN_UPSTREAM_SYMBOL: &str = "? ";
pub const GREEN_TICK_SYMBOL: &str = "✔ ";
pub const RED_CROSS_SYMBOL: &str = "✘ ";
pub const AGENT_WORKING_SYMBOL: &str = "🤖";
pub const AGENT_BLOCKED_SYMBOL: &str = "❓";
pub const AGENT_WAITING_SYMBOL: &str = "💬";
pub const AGENT_WARNING_SYMBOL: &str = "⚠️";
pub const RUN_UNREAD_SYMBOL: &str = "✨";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentMarker {
    Working,
    Blocked,
    Waiting,
    Warning,
    Custom(String),
}

impl AgentMarker {
    pub fn from_raw(raw: &str) -> Self {
        match raw.trim() {
            AGENT_WORKING_SYMBOL => Self::Working,
            AGENT_BLOCKED_SYMBOL => Self::Blocked,
            AGENT_WAITING_SYMBOL => Self::Waiting,
            AGENT_WARNING_SYMBOL => Self::Warning,
            other => Self::Custom(other.to_string()),
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Working => AGENT_WORKING_SYMBOL,
            Self::Blocked => AGENT_BLOCKED_SYMBOL,
            Self::Waiting => AGENT_WAITING_SYMBOL,
            Self::Warning => AGENT_WARNING_SYMBOL,
            Self::Custom(s) => s.as_str(),
        }
    }

    pub fn attention_priority(&self) -> u8 {
        match self {
            Self::Blocked => 0,
            Self::Waiting => 1,
            Self::Working => 2,
            Self::Warning | Self::Custom(_) => 3,
        }
    }

    pub fn needs_user_attention(&self) -> bool {
        matches!(self, Self::Blocked | Self::Waiting)
    }
}

pub fn sync_symbols_help_section() -> String {
    format!(
        "Meaning of the symbols:\n\
         \x20 * {}: upstream only, (there might be a local branch as well)\n\
         \x20 * {}: the branch is up to date with upstream\n\
         \x20 * {}: upstream is behind local branch, you need to push\n\
         \x20 * {}: local branch is behind upstream, you need to pull\n\
         \x20 * {}: local branch and upstream have diverged\n\
         \x20 * {}: local only, there is no known upstream",
        color_str(UPSTREAM_ONLY_SYMBOL, "green"),
        color_str(UP_TO_DATE_SYMBOL, "green"),
        color_str(NEED_PUSH_SYMBOL, "orange"),
        color_str(NEED_PULL_SYMBOL, "orange"),
        color_str(DIVERGED_SYMBOL, "red"),
        color_str(UNKNOWN_UPSTREAM_SYMBOL, "red"),
    )
}

pub fn agent_symbols_help_section() -> String {
    format!(
        "Agent harness icons (set via `vignoble plugin install`):\n\
         \x20 * {} : coding agent is actively working in the worktree\n\
         \x20 * {} : coding agent is blocked on a question or permission prompt\n\
         \x20 * {} : coding agent is idle or waiting for user input",
        AGENT_WORKING_SYMBOL, AGENT_BLOCKED_SYMBOL, AGENT_WAITING_SYMBOL,
    )
}

pub fn format_config_help_section(
    active_paths: &[PathBuf],
    include_parcelles_toml: bool,
) -> String {
    if active_paths.is_empty() {
        let parcelles_line = if include_parcelles_toml {
            format!(
                "\n  - {} (dynamic parcelle registry)",
                color_str("~/.config/vignoble/parcelles.toml", "cyan"),
            )
        } else {
            String::new()
        };
        format!(
            "Configuration:\n\
             \x20 No configuration file found (using built-in defaults).\n\
             \x20 You can configure vignoble in:\n\
             \x20   - {} or {} (global){}\n\
             \x20   - {} (per-repository)\n\
             \x20   - {} or {} (local directory or any parent directory)",
            color_str("~/.config/vignoble/config.toml", "cyan"),
            color_str("~/.config/vignoble.toml", "cyan"),
            parcelles_line,
            color_str("~/.config/vignoble/repos/<repo>.toml", "cyan"),
            color_str("./.vignoble", "cyan"),
            color_str("./.vignoble.toml", "cyan"),
        )
    } else {
        let list = active_paths
            .iter()
            .map(|p| format!("  * {}", color_str(&p.display().to_string(), "cyan")))
            .collect::<Vec<_>>()
            .join("\n");
        format!(
            "Configuration files in use (lowest to highest precedence):\n{}",
            list
        )
    }
}

/// Print `Err` to stderr and terminate the process with exit code 0 on `Ok` or 1 on `Err`.
pub fn exit_on_cli_result<E: std::fmt::Display + std::fmt::Debug>(
    result: std::result::Result<(), E>,
    debug: bool,
) -> ! {
    if let Err(err) = result {
        if debug {
            eprintln!("{:?}", err);
        } else {
            eprintln!("{}", color_str(&format!("Error: {}", err), "red"));
        }
        std::process::exit(1);
    }
    std::process::exit(0);
}

pub fn color_str(text: &str, color_name: &str) -> String {
    let style = match color_name {
        "red" => Style::new().red(),
        "green" => Style::new().green(),
        "orange" | "yellow" => Style::new().yellow(),
        "blue" => Style::new().blue(),
        "magenta" | "purple" => Style::new().magenta(),
        "cyan" => Style::new().cyan(),
        "grey" | "gray" => Style::new().dim(),
        "bold" => Style::new().bold(),
        _ => Style::new(),
    };
    style.apply_to(text).to_string()
}

pub fn markdown_skin() -> &'static MadSkin {
    static SKIN: OnceLock<MadSkin> = OnceLock::new();
    SKIN.get_or_init(|| {
        let luma = if io::stdin().is_terminal() && io::stdout().is_terminal() {
            terminal_light::luma()
        } else {
            terminal_light::env::bg_color().map(|c| terminal_light::Color::Ansi(c).luma())
        };
        match luma {
            Ok(luma) if luma > 0.6 => pi_light_skin(),
            _ => pi_dark_skin(),
        }
    })
}

fn pi_dark_skin() -> MadSkin {
    build_pi_skin(
        rgb(205, 154, 34),
        rgb(167, 152, 215),
        rgb(104, 183, 141),
        rgb(157, 165, 169),
    )
}

fn pi_light_skin() -> MadSkin {
    build_pi_skin(
        rgb(143, 104, 2),
        rgb(116, 89, 180),
        rgb(51, 126, 88),
        rgb(103, 113, 118),
    )
}

fn build_pi_skin(
    heading_fg: termimad::crossterm::style::Color,
    accent_fg: termimad::crossterm::style::Color,
    code_block_fg: termimad::crossterm::style::Color,
    muted_fg: termimad::crossterm::style::Color,
) -> MadSkin {
    let mut skin = MadSkin {
        paragraph: LineStyle::default(),
        bold: CompoundStyle::with_attr(Attribute::Bold),
        italic: CompoundStyle::with_attr(Attribute::Italic),
        strikeout: CompoundStyle::with_attr(Attribute::CrossedOut),
        inline_code: CompoundStyle::with_fg(accent_fg),
        code_block: CompoundStyle::with_fg(code_block_fg).into(),
        bullet: StyledChar::from_fg_char(accent_fg, '•'),
        quote_mark: StyledChar::new(
            CompoundStyle::new(Some(muted_fg), None, Attribute::Bold.into()),
            '▐',
        ),
        horizontal_rule: StyledChar::from_fg_char(muted_fg, '―'),
        table: CompoundStyle::with_fg(muted_fg).into(),
        ..Default::default()
    };
    for (idx, header) in skin.headers.iter_mut().enumerate() {
        header.align = Alignment::Left;
        header.compound_style = CompoundStyle::new(Some(heading_fg), None, Attribute::Bold.into());
        if idx == 0 {
            header.add_attr(Attribute::Underlined);
        }
    }
    for item in &mut skin.ordered_item_styles {
        item.index_style = CompoundStyle::with_fg(accent_fg);
        item.index_suffix = StyledChar::from_fg_char(accent_fg, '.');
    }
    skin
}

pub fn render_markdown_with_style(text: &str, styled: bool, width: Option<usize>) -> String {
    if !styled || text.is_empty() {
        return text.to_string();
    }
    let skin = markdown_skin();
    let rendered = match width.filter(|&w| w >= 20) {
        Some(w) => skin.text(text, Some(w)).to_string(),
        None => skin.text(text, None).to_string(),
    };
    if !text.ends_with('\n') && rendered.ends_with('\n') {
        rendered[..rendered.len() - 1].to_string()
    } else {
        rendered
    }
}

pub fn render_markdown(text: &str) -> String {
    let styled = console::colors_enabled();
    let width = if styled {
        let (w, _) = termimad::terminal_size();
        Some(w as usize)
    } else {
        None
    };
    render_markdown_with_style(text, styled, width)
}

/// Strip ANSI escape codes and control characters, collapse whitespace to single spaces, and remove trailing `"..."`.
pub fn sanitize_single_line_preview(text: &str) -> String {
    let stripped = console::strip_ansi_codes(text);
    let mut normalized = String::with_capacity(stripped.len());
    let mut pending_space = false;
    for ch in stripped.chars() {
        if ch.is_whitespace() {
            if !normalized.is_empty() {
                pending_space = true;
            }
        } else if ch.is_control() {
            continue;
        } else {
            if pending_space {
                normalized.push(' ');
                pending_space = false;
            }
            normalized.push(ch);
        }
    }
    let mut out = normalized.as_str();
    while let Some(without_dots) = out.strip_suffix("...").or_else(|| out.strip_suffix('…')) {
        out = without_dots.trim_end();
    }
    out.to_string()
}

fn is_cluster_continuation_char(c: char) -> bool {
    matches!(
        c,
        '\u{200c}'
            | '\u{200d}'
            | '\u{20e3}'
            | '\u{fe00}'..='\u{fe0f}'
            | '\u{e0100}'..='\u{e01ef}'
            | '\u{1f3fb}'..='\u{1f3ff}'
            | '\u{0300}'..='\u{036f}'
            | '\u{1ab0}'..='\u{1aff}'
            | '\u{1dc0}'..='\u{1dff}'
            | '\u{20d0}'..='\u{20ff}'
            | '\u{fe20}'..='\u{fe2f}'
    ) || {
        let mut buf = [0u8; 4];
        console::measure_text_width(c.encode_utf8(&mut buf)) == 0
    }
}

fn is_regional_indicator(c: char) -> bool {
    ('\u{1f1e6}'..='\u{1f1ff}').contains(&c)
}

fn is_cluster_boundary(s: &str, byte_idx: usize) -> bool {
    if byte_idx == 0 || byte_idx == s.len() {
        return s.is_char_boundary(byte_idx);
    }
    if !s.is_char_boundary(byte_idx) {
        return false;
    }
    let Some(prev_ch) = s[..byte_idx].chars().next_back() else {
        return true;
    };
    let Some(next_ch) = s[byte_idx..].chars().next() else {
        return true;
    };
    if prev_ch == '\u{200d}' || is_cluster_continuation_char(next_ch) {
        return false;
    }
    if is_regional_indicator(prev_ch) && is_regional_indicator(next_ch) {
        let preceding_ri_count = s[..byte_idx]
            .chars()
            .rev()
            .take_while(|&c| is_regional_indicator(c))
            .count();
        if preceding_ri_count % 2 == 1 {
            return false;
        }
    }
    true
}

fn collect_cluster_boundaries(s: &str) -> Vec<usize> {
    let mut bounds = Vec::with_capacity(s.len() + 1);
    bounds.push(0);
    for (idx, _) in s.char_indices().skip(1) {
        if is_cluster_boundary(s, idx) {
            bounds.push(idx);
        }
    }
    if bounds.last().copied() != Some(s.len()) {
        bounds.push(s.len());
    }
    bounds
}

fn clean_head_slice(head: &str) -> &str {
    let trimmed = head.trim_end();
    let without_ellipsis =
        trimmed.trim_end_matches(|c: char| c == '.' || c == '…' || c.is_whitespace());
    if without_ellipsis.is_empty() {
        trimmed
    } else {
        without_ellipsis
    }
}

fn clean_tail_slice(tail: &str) -> &str {
    let trimmed = tail.trim_start();
    let without_ellipsis =
        trimmed.trim_start_matches(|c: char| c == '.' || c == '…' || c.is_whitespace());
    if without_ellipsis.is_empty() {
        trimmed
    } else {
        without_ellipsis
    }
}

/// Sanitize `text` and middle-truncate it with `'…'` so its terminal display width never exceeds `max_width`.
pub fn middle_ellipsis_preview(text: &str, max_width: usize) -> String {
    let s = sanitize_single_line_preview(text);
    if s.is_empty() || max_width == 0 {
        return String::new();
    }
    let total_width = console::measure_text_width(&s);
    if total_width <= max_width {
        return s;
    }
    if max_width == 1 {
        return "…".to_string();
    }

    let budget = max_width - 1;
    let head_budget = budget.div_ceil(2);
    let boundaries = collect_cluster_boundaries(&s);

    let mut head_end = 0;
    for &end in &boundaries {
        if console::measure_text_width(&s[..end]) <= head_budget {
            head_end = end;
        } else {
            break;
        }
    }

    let head_initial = clean_head_slice(&s[..head_end]);
    let head_initial_width = console::measure_text_width(head_initial);
    let tail_budget = budget.saturating_sub(head_initial_width);

    let mut tail_start = s.len();
    for &start in boundaries.iter().rev() {
        if start < head_end {
            break;
        }
        if console::measure_text_width(&s[start..]) <= tail_budget {
            tail_start = start;
        } else {
            break;
        }
    }

    let tail = clean_tail_slice(&s[tail_start..]);
    let tail_width = console::measure_text_width(tail);
    let remaining_for_head = budget.saturating_sub(tail_width);

    for &end in &boundaries {
        if end > tail_start {
            break;
        }
        if console::measure_text_width(&s[..end]) <= remaining_for_head {
            head_end = end;
        } else {
            break;
        }
    }

    let head = clean_head_slice(&s[..head_end]);
    format!("{head}…{tail}")
}

/// Convert Unix epoch seconds to `(year, month, day, hour, minute, second)` in UTC.
pub fn unix_secs_to_ymdhms(secs: u64) -> (i64, u32, u32, u32, u32, u32) {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = (rem / 3_600) as u32;
    let minute = ((rem % 3_600) / 60) as u32;
    let second = (rem % 60) as u32;

    // Howard Hinnant's civil-from-days algorithm.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32, hour, minute, second)
}

/// Format the `--watch` header line with the refresh interval, sanitized command label, and UTC timestamp.
pub fn format_watch_header(interval_secs: u64, command_label: &str, unix_secs: u64) -> String {
    let clean_label = sanitize_single_line_preview(command_label);
    let (year, month, day, hour, minute, second) = unix_secs_to_ymdhms(unix_secs);
    let ts = format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC",
        year, month, day, hour, minute, second
    );
    format!(
        "{}   {}   {}",
        color_str(
            &format!("Every {}s: {}", interval_secs.max(1), clean_label),
            "bold"
        ),
        color_str(&ts, "grey"),
        color_str("(Ctrl+C to exit)", "grey"),
    )
}

/// Resolve terminal height to a safe row count (`24` when `raw_rows` is `0`, clamped to at least `2`).
pub fn resolve_terminal_rows(raw_rows: u16) -> usize {
    let rows = if raw_rows == 0 { 24 } else { raw_rows as usize };
    rows.max(2)
}

/// Clamp `frame` to fit within `raw_rows` terminal rows and append a dim `… (N more lines)` footer when truncated.
pub fn clamp_watch_frame(frame: &str, raw_rows: u16) -> Vec<String> {
    let rows = resolve_terminal_rows(raw_rows);
    let lines: Vec<&str> = frame.lines().collect();
    if lines.len() <= rows {
        return lines.into_iter().map(str::to_string).collect();
    }
    let keep = rows - 1;
    let omitted = lines.len() - keep;
    let mut clamped: Vec<String> = lines[..keep].iter().map(|l| (*l).to_string()).collect();
    clamped.push(color_str(&format!("… ({} more lines)", omitted), "grey"));
    clamped
}

/// Format clamped watch lines for an in-place alternate-screen repaint without a trailing newline on the final line.
pub fn format_alt_screen_repaint(clamped_lines: &[String]) -> String {
    if clamped_lines.is_empty() {
        return "\x1b[H\x1b[K\x1b[J".to_string();
    }
    let mut out = String::from("\x1b[H");
    for (idx, line) in clamped_lines.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str(line);
        out.push_str("\x1b[K");
    }
    out.push_str("\x1b[J");
    out
}

/// Enter the terminal alternate screen buffer and hide the cursor while active, restoring both on drop.
pub struct AltScreenGuard {
    active: bool,
}

impl AltScreenGuard {
    pub fn enter() -> io::Result<Self> {
        Self::enter_if_tty(io::stdout().is_terminal())
    }

    pub fn enter_if_tty(is_tty: bool) -> io::Result<Self> {
        let mut stdout = io::stdout();
        Self::enter_writer(&mut stdout, is_tty)
    }

    pub fn enter_writer<W: Write>(writer: &mut W, is_tty: bool) -> io::Result<Self> {
        if is_tty {
            writer.write_all(b"\x1b[?1049h\x1b[?25l")?;
            writer.flush()?;
        }
        Ok(Self { active: is_tty })
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn leave_writer<W: Write>(&mut self, writer: &mut W) -> io::Result<()> {
        if self.active {
            self.active = false;
            writer.write_all(b"\x1b[?25h\x1b[?1049l")?;
            writer.flush()?;
        }
        Ok(())
    }
}

impl Drop for AltScreenGuard {
    fn drop(&mut self) {
        if self.active {
            let mut stdout = io::stdout();
            let _ = stdout.write_all(b"\x1b[?25h\x1b[?1049l");
            let _ = stdout.flush();
        }
    }
}

/// Run a live refresh loop on `stdout` every `interval_secs` seconds until interrupted by `SIGINT`.
pub fn run_watch_loop<F, E>(
    interval_secs: u64,
    command_label: &str,
    render_frame: F,
) -> io::Result<()>
where
    F: FnMut() -> std::result::Result<String, E>,
    E: std::fmt::Display,
{
    let sigint = crate::ssh::SigintGuard::install();
    let is_tty = io::stdout().is_terminal();
    let mut stdout = io::stdout();
    run_watch_loop_with(
        &mut stdout,
        is_tty,
        || termimad::terminal_size().1,
        std::time::Duration::from_secs(interval_secs.max(1)),
        command_label,
        &sigint,
        None,
        render_frame,
    )
}

/// Run a watch loop against a custom `Write` sink with explicit TTY, row-size, signal, and tick-count controls.
#[allow(clippy::too_many_arguments)]
pub fn run_watch_loop_with<W, R, F, E>(
    writer: &mut W,
    is_tty: bool,
    mut terminal_rows: R,
    interval: std::time::Duration,
    command_label: &str,
    sigint: &crate::ssh::SigintGuard,
    max_ticks: Option<usize>,
    mut render_frame: F,
) -> io::Result<()>
where
    W: Write,
    R: FnMut() -> u16,
    F: FnMut() -> std::result::Result<String, E>,
    E: std::fmt::Display,
{
    if max_ticks == Some(0) {
        return Ok(());
    }

    let mut alt_guard = match AltScreenGuard::enter_writer(writer, is_tty) {
        Ok(guard) => guard,
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => return Ok(()),
        Err(err) => return Err(err),
    };

    let interval_secs = interval.as_secs().max(1);
    let mut ticks = 0usize;

    let final_body = loop {
        let body = match render_frame() {
            Ok(rendered) => rendered,
            Err(err) => {
                let clean_err = sanitize_single_line_preview(&err.to_string());
                format!("{}\n", color_str(&format!("Error: {}", clean_err), "red"))
            }
        };

        if is_tty {
            let now_secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let header = format_watch_header(interval_secs, command_label, now_secs);
            let body_trimmed = body.trim_end_matches('\n');
            let full_frame = if body_trimmed.is_empty() {
                header
            } else {
                format!("{header}\n\n{body_trimmed}")
            };
            let clamped = clamp_watch_frame(&full_frame, terminal_rows());
            let repaint = format_alt_screen_repaint(&clamped);
            let write_res = writer
                .write_all(repaint.as_bytes())
                .and_then(|()| writer.flush());
            if let Err(err) = write_res {
                if err.kind() == io::ErrorKind::BrokenPipe {
                    let _ = alt_guard.leave_writer(writer);
                    return Ok(());
                }
                return Err(err);
            }
        } else {
            let mut write_res = writer.write_all(body.as_bytes());
            if write_res.is_ok() && !body.is_empty() && !body.ends_with('\n') {
                write_res = writer.write_all(b"\n");
            }
            if write_res.is_ok() {
                write_res = writer.flush();
            }
            if let Err(err) = write_res {
                if err.kind() == io::ErrorKind::BrokenPipe {
                    return Ok(());
                }
                return Err(err);
            }
        }

        ticks += 1;
        if max_ticks.is_some_and(|max| ticks >= max) {
            break body;
        }
        if sigint.is_interrupted() || sigint.sleep(interval) {
            break body;
        }
    };

    let was_alt_screen = alt_guard.is_active();
    if let Err(err) = alt_guard.leave_writer(writer) {
        if err.kind() == io::ErrorKind::BrokenPipe {
            return Ok(());
        }
        return Err(err);
    }

    if was_alt_screen {
        let mut write_res = writer.write_all(final_body.as_bytes());
        if write_res.is_ok() && !final_body.is_empty() && !final_body.ends_with('\n') {
            write_res = writer.write_all(b"\n");
        }
        if write_res.is_ok() {
            write_res = writer.flush();
        }
        if let Err(err) = write_res {
            if err.kind() == io::ErrorKind::BrokenPipe {
                return Ok(());
            }
            return Err(err);
        }
    }

    Ok(())
}

/// Prompt the user with `<question> (yes/no/quit)` on stdout.
/// Returns `Ok(true)` for yes (or empty input), `Ok(false)` for no, or exits 0 on quit.
pub fn prompt_yes_no(question: &str) -> io::Result<bool> {
    loop {
        print!("{} (yes/no/quit) ", question);
        io::stdout().flush()?;

        let mut input = String::new();
        let bytes = io::stdin().read_line(&mut input)?;
        if bytes == 0 {
            return Ok(false);
        }

        let choice = input.trim().to_lowercase();
        match choice.as_str() {
            "" | "y" | "ye" | "yes" => return Ok(true),
            "n" | "no" => return Ok(false),
            "q" | "qu" | "qui" | "quit" => std::process::exit(0),
            _ => {
                println!("Please respond with 'yes', 'no' or 'quit'");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sync_symbols_help_section_includes_all_sync_symbols() {
        let section = sync_symbols_help_section();
        assert!(section.starts_with("Meaning of the symbols:"));
        for sym in [
            UPSTREAM_ONLY_SYMBOL.trim(),
            UP_TO_DATE_SYMBOL.trim(),
            NEED_PUSH_SYMBOL.trim(),
            NEED_PULL_SYMBOL.trim(),
            DIVERGED_SYMBOL.trim(),
            UNKNOWN_UPSTREAM_SYMBOL.trim(),
        ] {
            assert!(section.contains(sym), "missing symbol {}", sym);
        }
    }

    #[test]
    fn test_agent_symbols_help_section_includes_agent_icons() {
        let section = agent_symbols_help_section();
        assert!(section.starts_with("Agent harness icons"));
        assert!(section.contains(AGENT_WORKING_SYMBOL));
        assert!(section.contains(AGENT_BLOCKED_SYMBOL));
        assert!(section.contains(AGENT_WAITING_SYMBOL));
    }

    #[test]
    fn test_format_config_help_section_with_and_without_parcelles_toml() {
        let without_parcelles = format_config_help_section(&[], false);
        assert!(without_parcelles.contains("No configuration file found"));
        assert!(without_parcelles.contains("~/.config/vignoble/config.toml"));
        assert!(without_parcelles.contains("~/.config/vignoble.toml"));
        assert!(!without_parcelles.contains("~/.config/vignoble/parcelles.toml"));
        assert!(without_parcelles.contains("~/.config/vignoble/repos/<repo>.toml"));
        assert!(without_parcelles.contains("./.vignoble"));
        assert!(without_parcelles.contains("./.vignoble.toml"));

        let with_parcelles = format_config_help_section(&[], true);
        assert!(with_parcelles.contains("~/.config/vignoble/config.toml"));
        assert!(with_parcelles.contains("~/.config/vignoble/parcelles.toml"));
        assert!(with_parcelles.contains("~/.config/vignoble/repos/<repo>.toml"));
        assert!(with_parcelles.contains("./.vignoble"));
        assert!(with_parcelles.contains("./.vignoble.toml"));

        let active = vec![
            PathBuf::from("/Users/dev/.config/vignoble/config.toml"),
            PathBuf::from("/repo/.vignoble.toml"),
        ];
        let active_section = format_config_help_section(&active, true);
        assert!(active_section
            .starts_with("Configuration files in use (lowest to highest precedence):"));
        assert!(active_section.contains("/Users/dev/.config/vignoble/config.toml"));
        assert!(active_section.contains("/repo/.vignoble.toml"));
    }

    #[test]
    fn test_agent_marker_parsing_priority_and_attention() {
        let working = AgentMarker::from_raw("🤖");
        assert_eq!(working, AgentMarker::Working);
        assert_eq!(working.as_str(), AGENT_WORKING_SYMBOL);
        assert_eq!(working.attention_priority(), 2);
        assert!(!working.needs_user_attention());

        let blocked = AgentMarker::from_raw(" ❓ ");
        assert_eq!(blocked, AgentMarker::Blocked);
        assert_eq!(blocked.as_str(), AGENT_BLOCKED_SYMBOL);
        assert_eq!(blocked.attention_priority(), 0);
        assert!(blocked.needs_user_attention());

        let waiting = AgentMarker::from_raw("💬");
        assert_eq!(waiting, AgentMarker::Waiting);
        assert_eq!(waiting.as_str(), AGENT_WAITING_SYMBOL);
        assert_eq!(waiting.attention_priority(), 1);
        assert!(waiting.needs_user_attention());

        let warning = AgentMarker::from_raw("⚠️");
        assert_eq!(warning, AgentMarker::Warning);
        assert_eq!(warning.as_str(), AGENT_WARNING_SYMBOL);
        assert_eq!(warning.attention_priority(), 3);
        assert!(!warning.needs_user_attention());

        let custom = AgentMarker::from_raw("🔧");
        assert_eq!(custom, AgentMarker::Custom("🔧".to_string()));
        assert_eq!(custom.as_str(), "🔧");
        assert_eq!(custom.attention_priority(), 3);
        assert!(!custom.needs_user_attention());

        assert!(blocked.attention_priority() < waiting.attention_priority());
        assert!(waiting.attention_priority() < working.attention_priority());
        assert!(working.attention_priority() < warning.attention_priority());
    }

    #[test]
    fn test_render_markdown_with_style_formats_when_enabled_and_preserves_raw_when_disabled() {
        let md = "## Heading\n\n- **Bold item** with `code`\n";
        let unstyled = render_markdown_with_style(md, false, Some(80));
        assert_eq!(unstyled, md);

        let styled = render_markdown_with_style(md, true, Some(80));
        assert!(styled.contains("Heading"));
        assert!(styled.contains("Bold item"));
        assert!(styled.contains("code"));
        assert!(styled.contains("\x1b["));
    }

    #[test]
    fn test_sanitize_and_middle_ellipsis_preview_invariants() {
        let sanitize_cases = [
            (
                "\x1b[31mImplement\x1b[0m \x1b[1;32mOAuth2\x1b[0m...",
                "Implement OAuth2",
            ),
            ("  line 1\r\n\t  line 2  ", "line 1 line 2"),
            ("ab\x07cd\x00ef\x08gh\x7fij", "abcdefghij"),
            ("pre-truncated preview...   ...", "pre-truncated preview"),
            ("unicode ellipsis preview…  ...", "unicode ellipsis preview"),
            ("   \r\n\t\x07\x1b[31m\x1b[0m...  ", ""),
        ];
        for (raw, expected) in sanitize_cases {
            let actual = sanitize_single_line_preview(raw);
            assert_eq!(actual, expected, "raw input: {raw:?}");
            assert!(!actual.contains('\x1b'));
            assert!(!actual.chars().any(char::is_control));
            assert!(!actual.ends_with("..."));
            assert!(!actual.ends_with('…'));
        }

        assert_eq!(middle_ellipsis_preview("hello world", 0), "");
        assert_eq!(middle_ellipsis_preview("   \n\t  ", 10), "");
        assert_eq!(middle_ellipsis_preview("a", 1), "a");
        assert_eq!(middle_ellipsis_preview("ab", 1), "…");
        assert_eq!(middle_ellipsis_preview("日本語", 1), "…");
        assert_eq!(middle_ellipsis_preview("exact fit", 9), "exact fit");

        let ascii = middle_ellipsis_preview(
            "\x1b[36mAdd unit tests for refresh token endpoint...\x1b[0m",
            26,
        );
        assert!(ascii.contains('…'));
        assert!(ascii.starts_with("Add unit"));
        assert!(ascii.ends_with("endpoint"));
        assert!(!ascii.contains("...…"));
        assert!(!ascii.ends_with("..."));
        assert!(console::measure_text_width(&ascii) <= 26);

        let samples = [
            "Add unit tests for refresh token flow...",
            "日本語のテキストを中間省略するテスト文字列",
            "⚠️ warning ⚠️ alert ⚠️ check",
            "👩‍💻 coding 👩‍💻 worker 👩‍💻 session",
            "e\u{0301}clair cafe\u{0301} re\u{0301}sume\u{0301}",
            "prefix... middle text suffix...",
            "🇫🇷🇩🇪🇯🇵 flag sequence test",
        ];
        for sample in samples {
            for max_width in 0..=30 {
                let out = middle_ellipsis_preview(sample, max_width);
                let width = console::measure_text_width(&out);
                assert!(
                    width <= max_width,
                    "width {width} > max_width {max_width} for {sample:?} -> {out:?}"
                );
                assert!(!out.contains('\x1b'));
                assert!(!out.chars().any(char::is_control));
                assert!(!out.contains("...…"), "double ellipsis in {out:?}");
                assert!(
                    !out.contains("..…"),
                    "adjacent dots before ellipsis in {out:?}"
                );
                assert!(
                    !out.contains("…."),
                    "adjacent dot after ellipsis in {out:?}"
                );
                assert!(!out.contains("……"), "adjacent unicode ellipses in {out:?}");
                assert!(!out.ends_with("..."), "trailing '...' in {out:?}");
                if let Some((head, tail)) = out.split_once('…') {
                    assert_eq!(
                        console::measure_text_width(head) + 1 + console::measure_text_width(tail),
                        width
                    );
                    assert!(
                        !head.ends_with('\u{200d}'),
                        "head ended with dangling ZWJ in {out:?}"
                    );
                    if let Some(first_tail_char) = tail.chars().next() {
                        assert!(
                            !is_cluster_continuation_char(first_tail_char),
                            "tail started with continuation char {first_tail_char:?} in {out:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn test_watch_loop_clamping_tty_and_non_tty_termination() {
        assert_eq!(resolve_terminal_rows(0), 24);
        assert_eq!(resolve_terminal_rows(1), 2);
        assert_eq!(resolve_terminal_rows(30), 30);

        let header = format_watch_header(10, "saisonnier\n\x1b[31mlist --short\x07", 0);
        let plain_header = console::strip_ansi_codes(&header);
        assert_eq!(
            plain_header,
            "Every 10s: saisonnier list --short   1970-01-01 00:00:00 UTC   (Ctrl+C to exit)"
        );

        let five_lines = "line 1\nline 2\nline 3\nline 4\nline 5";
        let unclamped = clamp_watch_frame(five_lines, 5);
        assert_eq!(unclamped.len(), 5);
        assert_eq!(unclamped[4], "line 5");

        let clamped = clamp_watch_frame(five_lines, 4);
        assert_eq!(clamped.len(), 4);
        assert_eq!(clamped[0], "line 1");
        assert_eq!(clamped[1], "line 2");
        assert_eq!(clamped[2], "line 3");
        assert_eq!(console::strip_ansi_codes(&clamped[3]), "… (2 more lines)");

        let repaint = format_alt_screen_repaint(&clamped);
        assert!(repaint.starts_with("\x1b[Hline 1\x1b[K\n"));
        assert!(repaint.ends_with("\x1b[K\x1b[J"));
        assert!(!repaint.ends_with("\n\x1b[J"));

        // Non-TTY watch loop: writes frames without alt-screen escapes, renders transient errors
        // in-frame without aborting, and does not duplicate the final frame on exit.
        let sigint = crate::ssh::SigintGuard::install();
        let mut non_tty_buf = Vec::new();
        let mut tick = 0usize;
        run_watch_loop_with(
            &mut non_tty_buf,
            false,
            || 24,
            std::time::Duration::from_millis(1),
            "saisonnier list",
            &sigint,
            Some(3),
            || -> std::result::Result<String, &'static str> {
                tick += 1;
                match tick {
                    1 => Ok("frame 1\n".to_string()),
                    2 => Err("transient\r\n\x1b[31mlock error\x07"),
                    _ => Ok("frame 3".to_string()),
                }
            },
        )
        .unwrap();
        let non_tty_str = String::from_utf8(non_tty_buf).unwrap();
        let non_tty_plain = console::strip_ansi_codes(&non_tty_str);
        assert!(!non_tty_str.contains("\x1b[?1049h"));
        assert!(!non_tty_str.contains("\x1b[H"));
        assert_eq!(
            non_tty_plain,
            "frame 1\nError: transient lock error\nframe 3\n"
        );

        // Pre-triggered SigintGuard stops after the first rendered frame without waiting.
        let triggered_guard = crate::ssh::SigintGuard::install();
        triggered_guard.trigger();
        let mut sigint_buf = Vec::new();
        let mut sigint_ticks = 0usize;
        run_watch_loop_with(
            &mut sigint_buf,
            false,
            || 24,
            std::time::Duration::from_secs(60),
            "saisonnier list",
            &triggered_guard,
            None,
            || -> std::result::Result<String, &'static str> {
                sigint_ticks += 1;
                Ok("single tick\n".to_string())
            },
        )
        .unwrap();
        assert_eq!(sigint_ticks, 1);
        assert_eq!(String::from_utf8(sigint_buf).unwrap(), "single tick\n");

        // TTY watch loop: enters alt screen, clamps frame height, leaves alt screen first,
        // and then prints the full unclamped final frame to stdout.
        let tty_guard = crate::ssh::SigintGuard::install();
        let mut tty_buf = Vec::new();
        run_watch_loop_with(
            &mut tty_buf,
            true,
            || 4,
            std::time::Duration::from_millis(1),
            "saisonnier list --short",
            &tty_guard,
            Some(1),
            || -> std::result::Result<String, &'static str> {
                Ok("row 1\nrow 2\nrow 3\nrow 4\n".to_string())
            },
        )
        .unwrap();
        let tty_str = String::from_utf8(tty_buf).unwrap();
        assert!(tty_str.starts_with("\x1b[?1049h\x1b[?25l\x1b[H"));
        let leave_idx = tty_str.find("\x1b[?25h\x1b[?1049l").unwrap();
        let during_alt = console::strip_ansi_codes(&tty_str[..leave_idx]);
        assert!(during_alt.contains("… (3 more lines)"));
        assert!(!during_alt.contains("row 4"));
        let after_leave = &tty_str[leave_idx + "\x1b[?25h\x1b[?1049l".len()..];
        assert_eq!(after_leave, "row 1\nrow 2\nrow 3\nrow 4\n");

        // BrokenPipe exits cleanly with Ok(()) in both non-TTY and TTY modes.
        struct BrokenPipeWriter;
        impl Write for BrokenPipeWriter {
            fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "pipe closed"))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let mut bp_writer = BrokenPipeWriter;
        assert!(run_watch_loop_with(
            &mut bp_writer,
            false,
            || 24,
            std::time::Duration::from_millis(1),
            "saisonnier list",
            &sigint,
            Some(2),
            || -> std::result::Result<String, &'static str> { Ok("frame".to_string()) },
        )
        .is_ok());
        assert!(run_watch_loop_with(
            &mut bp_writer,
            true,
            || 24,
            std::time::Duration::from_millis(1),
            "saisonnier list",
            &sigint,
            Some(2),
            || -> std::result::Result<String, &'static str> { Ok("frame".to_string()) },
        )
        .is_ok());
    }
}
