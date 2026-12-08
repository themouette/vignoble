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
    while let Some(without_dots) = out.strip_suffix("...") {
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

fn clean_head_slice(mut head: &str) -> &str {
    head = head.trim_end();
    while let Some(without_dots) = head.strip_suffix("...") {
        head = without_dots.trim_end();
    }
    head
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

    let tail = s[tail_start..].trim_start();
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
}
