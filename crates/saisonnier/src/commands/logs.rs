pub use crate::agent::{
    extract_session_id_from_jsonl, format_session_jsonl_line, format_session_jsonl_with_companion,
    resolve_session_jsonl_path, resolve_session_jsonl_path_with_context,
};
use crate::{
    agent::{
        format_session_jsonl, format_session_jsonl_with_companion_state,
        profile_redirects_stdout_to_session, CompanionStreamState,
    },
    commands::{
        exec, is_receipt_process_alive, reconcile_crashed_worktree, reconcile_running_receipts,
        resolve_crashed_end_sha, resolve_receipt_worktree_path, resolve_run_target,
        ExecutionContext,
    },
    config::EffectiveConfig,
    parcelle,
    store::{now_iso8601_utc, RunReceipt, RunStatus, RunTurn, VignobleStore},
    tmux,
};
use anyhow::{bail, Context, Result};
use clap::Args;
use cli_core::{config::PathExpandContext, ssh::SigintGuard, ui::render_markdown};
use git_core::worktree::list_worktrees;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::thread;
use std::time::Duration;

#[derive(Args, Debug, Clone, Default)]
pub struct LogsArgs {
    /// Target cep, branch, or run ID whose log to view
    pub run_id: String,

    /// View log for a specific turn (1-based index or turn ID prefix)
    #[arg(short = 't', long = "turn", value_name = "TURN")]
    pub turn: Option<String>,

    /// Follow log output as the saisonnier runs
    #[arg(short = 'f', long = "follow")]
    pub follow: bool,

    /// Show only the last N lines (shows entire log when omitted)
    #[arg(short = 'n', long = "lines")]
    pub lines: Option<usize>,

    /// Print raw log text without Markdown formatting
    #[arg(long = "raw")]
    pub raw: bool,

    /// Target local or remote parcelle configured in parcelles.toml or [parcelle.<name>]
    #[arg(short = 'P', long = "parcelle")]
    pub parcelle: Option<String>,
}

pub(crate) fn build_forwarded_logs_args(args: &LogsArgs) -> Vec<String> {
    let mut forwarded = vec!["logs".to_string(), args.run_id.clone()];
    if let Some(ref turn) = args.turn {
        forwarded.push("--turn".to_string());
        forwarded.push(turn.clone());
    }
    if args.follow {
        forwarded.push("--follow".to_string());
    }
    if let Some(n) = args.lines {
        forwarded.push("--lines".to_string());
        forwarded.push(n.to_string());
    }
    if args.raw {
        forwarded.push("--raw".to_string());
    }
    forwarded
}

fn resolve_turn<'a>(turns: &'a [RunTurn], turn_spec: &str) -> Result<(usize, &'a RunTurn)> {
    let spec = turn_spec.trim();
    if spec.is_empty() {
        bail!("Turn selector cannot be empty");
    }
    if turns.is_empty() {
        bail!("Run has no recorded turns");
    }

    if let Ok(idx) = spec.parse::<usize>() {
        if idx == 0 {
            bail!(
                "Turn index 0 is out of range (expected 1..={})",
                turns.len()
            );
        }
        if idx <= turns.len() {
            return Ok((idx - 1, &turns[idx - 1]));
        }
        if let Some((i, exact)) = turns.iter().enumerate().find(|(_, t)| t.turn_id == spec) {
            return Ok((i, exact));
        }
        let prefix_matches: Vec<(usize, &RunTurn)> = turns
            .iter()
            .enumerate()
            .filter(|(_, t)| t.turn_id.starts_with(spec))
            .collect();
        return match prefix_matches.as_slice() {
            [(i, only)] => Ok((*i, *only)),
            [] => bail!(
                "Turn index {} is out of range (expected 1..={})",
                idx,
                turns.len()
            ),
            _ => bail!("Turn ID prefix '{}' is ambiguous", spec),
        };
    }

    if let Some((i, exact)) = turns.iter().enumerate().find(|(_, t)| t.turn_id == spec) {
        return Ok((i, exact));
    }

    let prefix_matches: Vec<(usize, &RunTurn)> = turns
        .iter()
        .enumerate()
        .filter(|(_, t)| t.turn_id.starts_with(spec))
        .collect();
    match prefix_matches.as_slice() {
        [(i, only)] => Ok((*i, *only)),
        [] => bail!(
            "No turn found matching '{}' (expected 1..={} or turn ID prefix)",
            spec,
            turns.len()
        ),
        _ => bail!("Turn ID prefix '{}' is ambiguous", spec),
    }
}

pub fn execute(ctx: &ExecutionContext, args: &LogsArgs) -> Result<()> {
    if let Some(ref parcelle_name) = args.parcelle {
        let forwarded = build_forwarded_logs_args(args);
        return parcelle::relay_command(&ctx.config, parcelle_name, &forwarded, None, args.follow);
    }

    let sigint = args.follow.then(SigintGuard::install);

    {
        let _lock = ctx.store.acquire_tick_lock()?;
        reconcile_running_receipts(ctx)?;
    }

    let mut receipt = resolve_run_target(ctx, &args.run_id)?;
    ctx.store.mark_receipt_seen(&mut receipt);
    execute_resolved_with_sigint(ctx, &receipt, args, sigint.as_ref())
}

pub fn execute_resolved_with_sigint(
    ctx: &ExecutionContext,
    receipt: &RunReceipt,
    args: &LogsArgs,
    sigint: Option<&SigintGuard>,
) -> Result<()> {
    let turns = receipt.effective_turns();
    let was_running = match args.turn.as_deref() {
        Some(spec) => resolve_turn(&turns, spec)
            .map(|(idx, turn)| {
                idx + 1 == turns.len()
                    && turn.status == RunStatus::Running
                    && receipt.status == RunStatus::Running
            })
            .unwrap_or(false),
        None => receipt.status == RunStatus::Running,
    };
    let expand_ctx =
        PathExpandContext::from_env().unwrap_or_else(|_| PathExpandContext::for_home("."));
    let mut stdout = io::stdout();
    let stream_res = stream_run_logs_with_sigint(
        &ctx.store,
        &ctx.config,
        receipt,
        args,
        &mut stdout,
        Duration::from_millis(150),
        &expand_ctx,
        sigint,
    );

    if args.follow && was_running {
        if let Ok(mut updated) = ctx.store.read_receipt(&receipt.run_id) {
            if updated.status == RunStatus::Running && is_receipt_process_alive(&updated) {
                tmux::print_detach_notice(&updated.cep);
            } else if updated.status == RunStatus::Crashed {
                if let Ok(_lock) = ctx.store.acquire_tick_lock() {
                    let worktrees = list_worktrees(&ctx.git).unwrap_or_default();
                    let needs_hooks = updated.end_sha.is_none();
                    if needs_hooks {
                        let crashed_end_sha = resolve_crashed_end_sha(ctx, &worktrees, &updated);
                        updated.end_sha = crashed_end_sha.clone();
                        if let Some(turn) = updated.active_turn_mut() {
                            if turn.end_sha.is_none() {
                                turn.end_sha = crashed_end_sha;
                            }
                        }
                        let _ = ctx.store.write_receipt(&updated);
                        let wt_path = resolve_receipt_worktree_path(ctx, &worktrees, &updated);
                        let resolved_model = ctx.config.resolve_model(
                            &updated.profile,
                            updated.model.as_deref(),
                            None,
                        );
                        exec::run_terminal_hooks_with_options(
                            ctx,
                            &mut updated,
                            &wt_path,
                            resolved_model.as_deref(),
                            ExecutionContext::should_run_inline(false),
                            false,
                        );
                    }
                    let current_worktrees = list_worktrees(&ctx.git).unwrap_or_default();
                    reconcile_crashed_worktree(ctx, &current_worktrees, &mut updated);
                }
            }
        }
    }

    stream_res
}

pub fn stream_run_logs<W: Write>(
    store: &VignobleStore,
    config: &EffectiveConfig,
    receipt: &RunReceipt,
    args: &LogsArgs,
    out: &mut W,
    poll_interval: Duration,
) -> Result<()> {
    let expand_ctx =
        PathExpandContext::from_env().unwrap_or_else(|_| PathExpandContext::for_home("."));
    stream_run_logs_with_context(
        store,
        config,
        receipt,
        args,
        out,
        poll_interval,
        &expand_ctx,
    )
}

pub fn stream_run_logs_with_context<W: Write>(
    store: &VignobleStore,
    config: &EffectiveConfig,
    receipt: &RunReceipt,
    args: &LogsArgs,
    out: &mut W,
    poll_interval: Duration,
    expand_ctx: &PathExpandContext,
) -> Result<()> {
    let sigint = args.follow.then(SigintGuard::install);
    stream_run_logs_with_sigint(
        store,
        config,
        receipt,
        args,
        out,
        poll_interval,
        expand_ctx,
        sigint.as_ref(),
    )
}

#[allow(clippy::too_many_arguments)]
fn stream_run_logs_with_sigint<W: Write>(
    store: &VignobleStore,
    config: &EffectiveConfig,
    receipt: &RunReceipt,
    args: &LogsArgs,
    out: &mut W,
    poll_interval: Duration,
    expand_ctx: &PathExpandContext,
    sigint: Option<&SigintGuard>,
) -> Result<()> {
    let mut target_receipt = std::borrow::Cow::Borrowed(receipt);
    let mut active_turn_index = 0usize;
    if let Some(ref turn_spec) = args.turn {
        let turns = receipt.effective_turns();
        let (turn_index, turn) = resolve_turn(&turns, turn_spec)?;
        let is_active_running_turn = turn_index + 1 == turns.len()
            && turn.status == RunStatus::Running
            && receipt.status == RunStatus::Running;
        if !args.follow || !is_active_running_turn {
            let initial_content = read_turn_log_content_inner(
                config,
                receipt,
                turn_index,
                turn,
                expand_ctx,
                is_active_running_turn,
            )?;
            let to_print = match args.lines {
                Some(n) => tail_lines_with_newline(&initial_content, n),
                None => initial_content,
            };
            if !to_print.is_empty() {
                write_log_chunk_to(out, &to_print, args.raw)?;
            }
            return Ok(());
        }
        active_turn_index = turn_index;
        if turn.log_path != receipt.log_path {
            let mut owned = receipt.clone();
            owned.log_path = turn.log_path.clone();
            target_receipt = std::borrow::Cow::Owned(owned);
        }
    }
    let receipt = target_receipt.as_ref();

    let log_content = if receipt.log_path.is_file() {
        fs::read_to_string(&receipt.log_path)
            .with_context(|| format!("Failed to read log file {}", receipt.log_path.display()))?
    } else {
        String::new()
    };
    let mut log_offset = log_content.len() as u64;

    let mut session_offset = 0u64;
    let mut session_line_buf = String::new();
    let mut session_id_synced = false;
    let mut effective_session_id = receipt.session_id.clone();
    let mut companion_state = CompanionStreamState::default();
    // Only an active running turn reaches this point when `--turn` is set, so startup stderr
    // in the turn log must not disable the structured session transcript.
    let allow_session = receipt.interactive
        || log_content.trim().is_empty()
        || receipt.status == RunStatus::Running
        || profile_redirects_stdout_to_session(config, &receipt.profile)
        || read_formatted_session_jsonl_with_context(config, receipt, expand_ctx).is_some();
    let mut resolved_session_path = if allow_session {
        resolve_session_jsonl_path_with_context(config, receipt, expand_ctx)
    } else {
        None
    };

    let session_initial = if let Some(ref session_path) = resolved_session_path {
        if active_turn_index > 0 {
            if let Ok(raw) = fs::read_to_string(session_path) {
                session_offset = session_turn_start_offset(&raw, active_turn_index);
            }
        }
        read_new_bytes(session_path, &mut session_offset, &mut session_line_buf);
        if !session_id_synced {
            if let Some(minted_id) =
                sync_session_id_from_chunk(store, &receipt.run_id, &session_line_buf)
            {
                effective_session_id = minted_id;
                session_id_synced = true;
            }
        }
        let complete_only = args.follow && receipt.status == RunStatus::Running;
        let raw_initial = take_session_raw_chunk(&mut session_line_buf, complete_only);
        format_session_jsonl_with_companion_state(
            &raw_initial,
            session_path,
            &effective_session_id,
            complete_only,
            &mut companion_state,
        )
    } else {
        String::new()
    };

    let mut captured_snapshot = String::new();
    let mut emitted_from_capture = false;
    let (initial_content, mut using_session, mut emitted_from_session) =
        if !session_initial.is_empty() {
            (session_initial, true, true)
        } else if !log_content.trim().is_empty() {
            (log_content, false, false)
        } else if receipt.status == RunStatus::Running && !receipt.tmux_session.is_empty() {
            let captured = tmux::capture_pane_scrollback(&receipt.tmux_session).unwrap_or_default();
            if !captured.is_empty() {
                captured_snapshot = captured.clone();
                emitted_from_capture = true;
            }
            (captured, false, false)
        } else {
            (String::new(), false, false)
        };

    let to_print = match args.lines {
        Some(n) => tail_lines_with_newline(&initial_content, n),
        None => initial_content,
    };

    if !to_print.is_empty() {
        write_log_chunk_to(out, &to_print, args.raw)?;
    }

    if !args.follow {
        return Ok(());
    }

    let mut log_pending = String::new();
    let mut session_pending = String::new();

    loop {
        if allow_session {
            if resolved_session_path.is_none() {
                resolved_session_path =
                    resolve_session_jsonl_path_with_context(config, receipt, expand_ctx);
            }
            if let Some(ref session_path) = resolved_session_path {
                read_new_bytes(session_path, &mut session_offset, &mut session_line_buf);
                if !session_id_synced {
                    if let Some(minted_id) =
                        sync_session_id_from_chunk(store, &receipt.run_id, &session_line_buf)
                    {
                        effective_session_id = minted_id;
                        session_id_synced = true;
                    }
                }
                let raw_chunk = take_session_raw_chunk(&mut session_line_buf, true);
                let new_session = companion_state.format_parent_chunk_with_companions(
                    &raw_chunk,
                    session_path,
                    &effective_session_id,
                    true,
                );
                if !new_session.is_empty() {
                    using_session = true;
                    emitted_from_session = true;
                    session_pending.push_str(&new_session);
                    flush_ready_markdown_to(out, &mut session_pending, args.raw, false)?;
                }
            }
        }

        if !using_session {
            if emitted_from_capture && log_offset == 0 {
                if let Ok(full_log) = fs::read_to_string(&receipt.log_path) {
                    if !full_log.is_empty() {
                        log_offset = full_log.len() as u64;
                        let delta = diff_scrollback_suffix(&captured_snapshot, &full_log);
                        if !delta.is_empty() {
                            log_pending.push_str(delta);
                        }
                        captured_snapshot = full_log;
                    }
                }
            } else {
                read_new_bytes(&receipt.log_path, &mut log_offset, &mut log_pending);
            }
            if log_offset == 0 && !receipt.tmux_session.is_empty() {
                if let Some(captured) = tmux::capture_pane_scrollback(&receipt.tmux_session) {
                    let delta = diff_scrollback_suffix(&captured_snapshot, &captured);
                    if !delta.is_empty() {
                        log_pending.push_str(delta);
                    }
                    if !captured.is_empty() {
                        captured_snapshot = captured;
                        emitted_from_capture = true;
                    }
                }
            }
            flush_ready_markdown_to(out, &mut log_pending, args.raw, false)?;
        }

        if sigint.is_some_and(SigintGuard::is_interrupted) {
            if allow_session {
                let raw_remaining = take_session_raw_chunk(&mut session_line_buf, false);
                let final_session = if let Some(ref session_path) = resolved_session_path {
                    companion_state.format_parent_chunk_with_companions(
                        &raw_remaining,
                        session_path,
                        &effective_session_id,
                        false,
                    )
                } else {
                    format_session_jsonl(&raw_remaining)
                };
                if !final_session.is_empty() {
                    session_pending.push_str(&final_session);
                }
            }
            flush_ready_markdown_to(out, &mut session_pending, args.raw, true)?;
            flush_ready_markdown_to(out, &mut log_pending, args.raw, true)?;
            break;
        }

        let mut current = store.read_receipt(&receipt.run_id)?;
        if current.status == RunStatus::Running && !is_receipt_process_alive(&current) {
            current = store.read_receipt(&receipt.run_id)?;
            if current.status == RunStatus::Running {
                let finished_at = now_iso8601_utc();
                let crash_summary = Some(if !current.tmux_session.is_empty() {
                    "tmux session terminated unexpectedly".to_string()
                } else {
                    "inline worker process terminated unexpectedly".to_string()
                });
                current.finalize_active_turn(
                    RunStatus::Crashed,
                    current.end_sha.clone(),
                    Some(finished_at.clone()),
                    None,
                    crash_summary.clone(),
                );
                current.status = RunStatus::Crashed;
                current.finished_at = Some(finished_at);
                current.summary = crash_summary;
                store.write_receipt(&current)?;
            }
        }
        if current.status != RunStatus::Running {
            if allow_session {
                if resolved_session_path.is_none() {
                    resolved_session_path =
                        resolve_session_jsonl_path_with_context(config, &current, expand_ctx);
                }
                if let Some(ref session_path) = resolved_session_path {
                    read_new_bytes(session_path, &mut session_offset, &mut session_line_buf);
                    if !session_id_synced {
                        if let Some(minted_id) =
                            sync_session_id_from_chunk(store, &receipt.run_id, &session_line_buf)
                        {
                            effective_session_id = minted_id;
                        }
                    }
                    current = store.read_receipt(&receipt.run_id).unwrap_or(current);
                }
                let raw_remaining = take_session_raw_chunk(&mut session_line_buf, false);
                let final_session = if let Some(ref session_path) = resolved_session_path {
                    companion_state.format_parent_chunk_with_companions(
                        &raw_remaining,
                        session_path,
                        &effective_session_id,
                        false,
                    )
                } else {
                    format_session_jsonl(&raw_remaining)
                };
                if !final_session.is_empty() {
                    emitted_from_session = true;
                    session_pending.push_str(&final_session);
                }
                flush_ready_markdown_to(out, &mut session_pending, args.raw, true)?;
            }

            // `pi -p` / `claude -p` flushes the final assistant message to `.log` on exit.
            // Skip `.log` when `.session.jsonl` already emitted session events.
            if !emitted_from_session {
                if emitted_from_capture && log_offset == 0 {
                    if let Ok(full_log) = fs::read_to_string(&receipt.log_path) {
                        if !full_log.is_empty() {
                            let delta = diff_scrollback_suffix(&captured_snapshot, &full_log);
                            if !delta.is_empty() {
                                log_pending.push_str(delta);
                            }
                        }
                    }
                } else {
                    read_new_bytes(&receipt.log_path, &mut log_offset, &mut log_pending);
                }
                flush_ready_markdown_to(out, &mut log_pending, args.raw, true)?;
            }

            store.mark_receipt_seen(&mut current);
            break;
        }

        if let Some(guard) = sigint {
            let _ = guard.sleep(poll_interval);
        } else {
            thread::sleep(poll_interval);
        }
    }

    Ok(())
}

fn sync_session_id_from_chunk(store: &VignobleStore, run_id: &str, chunk: &str) -> Option<String> {
    let minted_id = extract_session_id_from_jsonl(chunk)?;
    if let Ok(mut current) = store.read_receipt(run_id) {
        if current.session_id != minted_id {
            current.session_id = minted_id.clone();
            let _ = store.write_receipt(&current);
        }
    }
    Some(minted_id)
}

pub fn read_formatted_session_jsonl_with_context(
    config: &EffectiveConfig,
    receipt: &RunReceipt,
    expand_ctx: &PathExpandContext,
) -> Option<String> {
    let session_path = resolve_session_jsonl_path_with_context(config, receipt, expand_ctx)?;
    let session_raw = fs::read_to_string(&session_path).ok()?;
    let effective_session_id = if !receipt.session_id.trim().is_empty() {
        receipt.session_id.clone()
    } else {
        extract_session_id_from_jsonl(&session_raw).unwrap_or_default()
    };
    let formatted =
        format_session_jsonl_with_companion(&session_raw, &session_path, &effective_session_id);
    if formatted.trim().is_empty() {
        None
    } else {
        Some(formatted)
    }
}

pub fn read_effective_log_content(
    config: &EffectiveConfig,
    receipt: &RunReceipt,
) -> Result<String> {
    let expand_ctx =
        PathExpandContext::from_env().unwrap_or_else(|_| PathExpandContext::for_home("."));
    read_effective_log_content_with_context(config, receipt, &expand_ctx)
}

pub fn read_effective_log_content_with_context(
    config: &EffectiveConfig,
    receipt: &RunReceipt,
    expand_ctx: &PathExpandContext,
) -> Result<String> {
    let log_content = if receipt.log_path.is_file() {
        fs::read_to_string(&receipt.log_path)
            .with_context(|| format!("Failed to read log file {}", receipt.log_path.display()))?
    } else {
        String::new()
    };

    if let Some(formatted) = read_formatted_session_jsonl_with_context(config, receipt, expand_ctx)
    {
        return Ok(formatted);
    }

    if log_content.trim().is_empty()
        && receipt.status == RunStatus::Running
        && !receipt.tmux_session.is_empty()
    {
        if let Some(captured) = tmux::capture_pane_scrollback(&receipt.tmux_session) {
            if !captured.trim().is_empty() {
                return Ok(captured);
            }
        }
    }

    Ok(log_content)
}

// Byte offsets where each turn starts in `.session.jsonl`.
// The first boundary line (or any formatted output before it) starts turn 1.
// Each later boundary line starts a new turn, even when the prior turn has no formatted output.
fn session_turn_start_offsets(content: &str) -> Vec<usize> {
    let mut starts = vec![0usize];
    let mut seen_turn_start = false;
    let mut offset = 0usize;
    for line in content.split_inclusive('\n') {
        if is_session_turn_boundary_line(line) {
            if seen_turn_start {
                starts.push(offset);
            } else {
                seen_turn_start = true;
            }
        } else if !seen_turn_start && !format_session_jsonl_line(line).trim().is_empty() {
            seen_turn_start = true;
        }
        offset += line.len();
    }
    starts
}

fn session_turn_start_offset(content: &str, target_turn_index: usize) -> u64 {
    if target_turn_index == 0 {
        return 0;
    }
    session_turn_start_offsets(content)
        .get(target_turn_index)
        .copied()
        .unwrap_or(content.len()) as u64
}

fn session_turn_slice(content: &str, turn_index: usize) -> Option<&str> {
    let starts = session_turn_start_offsets(content);
    let start = *starts.get(turn_index)?;
    let end = starts.get(turn_index + 1).copied().unwrap_or(content.len());
    Some(&content[start..end])
}

fn is_session_turn_boundary_line(line: &str) -> bool {
    let trimmed = line.trim();
    if !trimmed.starts_with('{') {
        return false;
    }
    let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
        return false;
    };
    let event_type = val.get("type").and_then(serde_json::Value::as_str);
    if event_type == Some("turn.started") {
        return true;
    }
    let msg = val.get("message").unwrap_or(&val);
    let role = msg
        .get("role")
        .and_then(serde_json::Value::as_str)
        .or(event_type);
    if role != Some("user") {
        return false;
    }
    if let Some(serde_json::Value::Array(items)) = msg.get("content") {
        if items.iter().any(|item| {
            matches!(
                item.get("type").and_then(serde_json::Value::as_str),
                Some("tool_result" | "toolResult")
            )
        }) {
            return false;
        }
    }
    true
}

pub fn read_turn_log_content(
    config: &EffectiveConfig,
    receipt: &RunReceipt,
    turn_index: usize,
    turn: &RunTurn,
) -> Result<String> {
    let expand_ctx =
        PathExpandContext::from_env().unwrap_or_else(|_| PathExpandContext::for_home("."));
    read_turn_log_content_with_context(config, receipt, turn_index, turn, &expand_ctx)
}

pub fn read_turn_log_content_with_context(
    config: &EffectiveConfig,
    receipt: &RunReceipt,
    turn_index: usize,
    turn: &RunTurn,
    expand_ctx: &PathExpandContext,
) -> Result<String> {
    read_turn_log_content_inner(config, receipt, turn_index, turn, expand_ctx, false)
}

fn read_turn_log_content_inner(
    config: &EffectiveConfig,
    receipt: &RunReceipt,
    turn_index: usize,
    turn: &RunTurn,
    expand_ctx: &PathExpandContext,
    prefer_session: bool,
) -> Result<String> {
    let turns = receipt.effective_turns();
    let log_content = if turn.log_path.is_file() {
        fs::read_to_string(&turn.log_path)
            .with_context(|| format!("Failed to read log file {}", turn.log_path.display()))?
    } else {
        String::new()
    };

    let log_is_shared = turns
        .iter()
        .enumerate()
        .any(|(i, other)| i != turn_index && other.log_path == turn.log_path);

    if !log_content.trim().is_empty()
        && !log_is_shared
        && !prefer_session
        && !profile_redirects_stdout_to_session(config, &receipt.profile)
    {
        if turns.len() > 1 {
            return Ok(log_content);
        }
        if read_formatted_session_jsonl_with_context(config, receipt, expand_ctx).is_none() {
            return Ok(log_content);
        }
    }

    if let Some(session_path) = resolve_session_jsonl_path_with_context(config, receipt, expand_ctx)
    {
        if let Ok(session_raw) = fs::read_to_string(&session_path) {
            if turns.len() <= 1 {
                let formatted = format_session_jsonl(&session_raw);
                if !formatted.trim().is_empty() {
                    return Ok(formatted);
                }
            } else {
                if let Some(slice) = session_turn_slice(&session_raw, turn_index) {
                    let session_id = if !receipt.session_id.trim().is_empty() {
                        receipt.session_id.clone()
                    } else {
                        extract_session_id_from_jsonl(&session_raw).unwrap_or_default()
                    };
                    let formatted =
                        format_session_jsonl_with_companion(slice, &session_path, &session_id);
                    if !formatted.trim().is_empty() {
                        return Ok(formatted);
                    }
                }
            }
        }
    }

    if !log_content.trim().is_empty() {
        return Ok(log_content);
    }

    if turn_index + 1 == turns.len()
        && turn.status == RunStatus::Running
        && receipt.status == RunStatus::Running
        && !receipt.tmux_session.is_empty()
    {
        if let Some(captured) = tmux::capture_pane_scrollback(&receipt.tmux_session) {
            if !captured.trim().is_empty() {
                return Ok(captured);
            }
        }
    }

    Ok(log_content)
}

pub fn read_inspect_log_tail(
    config: &EffectiveConfig,
    receipt: &RunReceipt,
    max_lines: usize,
) -> Option<String> {
    let expand_ctx =
        PathExpandContext::from_env().unwrap_or_else(|_| PathExpandContext::for_home("."));
    read_inspect_log_tail_with_context(config, receipt, max_lines, &expand_ctx)
}

pub fn read_inspect_log_tail_with_context(
    config: &EffectiveConfig,
    receipt: &RunReceipt,
    max_lines: usize,
    expand_ctx: &PathExpandContext,
) -> Option<String> {
    let has_log_file = receipt.log_path.is_file();
    let has_session_file =
        resolve_session_jsonl_path_with_context(config, receipt, expand_ctx).is_some();
    let can_capture_tmux = receipt.status == RunStatus::Running && !receipt.tmux_session.is_empty();
    if !has_log_file && !has_session_file && !can_capture_tmux {
        return None;
    }
    let content = read_effective_log_content_with_context(config, receipt, expand_ctx).ok()?;
    if !has_log_file && !has_session_file && content.trim().is_empty() {
        return None;
    }
    Some(tail_lines(&content, max_lines))
}

fn take_session_raw_chunk(session_line_buf: &mut String, complete_only: bool) -> String {
    if complete_only {
        let Some(last_newline) = session_line_buf.rfind('\n') else {
            return String::new();
        };
        session_line_buf.drain(..=last_newline).collect()
    } else {
        std::mem::take(session_line_buf)
    }
}

fn diff_scrollback_suffix<'a>(prev: &str, next: &'a str) -> &'a str {
    if prev.is_empty() {
        return next;
    }
    if let Some(rest) = next.strip_prefix(prev) {
        return rest;
    }
    let prev_trimmed = prev.trim_end_matches('\n');
    if !prev_trimmed.is_empty() {
        if let Some(rest) = next.strip_prefix(prev_trimmed) {
            return rest.strip_prefix('\n').unwrap_or(rest);
        }
    }
    if prev.contains(next) {
        return "";
    }
    next
}

fn read_new_bytes(path: &Path, offset: &mut u64, pending: &mut String) {
    if let Ok(mut file) = File::open(path) {
        let len = file.metadata().map(|m| m.len()).unwrap_or(0);
        if len > *offset && file.seek(SeekFrom::Start(*offset)).is_ok() {
            let mut buf = Vec::new();
            if file.read_to_end(&mut buf).is_ok() && !buf.is_empty() {
                *offset += buf.len() as u64;
                pending.push_str(&String::from_utf8_lossy(&buf));
            }
        }
    }
}

fn flush_ready_markdown_to<W: Write>(
    out: &mut W,
    pending: &mut String,
    raw: bool,
    force_all: bool,
) -> Result<()> {
    if pending.is_empty() {
        return Ok(());
    }
    if raw || force_all {
        let chunk = std::mem::take(pending);
        return write_log_chunk_to(out, &chunk, raw);
    }
    let Some(last_newline) = pending.rfind('\n') else {
        return Ok(());
    };
    let complete_lines = &pending[..=last_newline];
    if has_unclosed_code_fence(complete_lines) {
        return Ok(());
    }
    let chunk: String = pending.drain(..=last_newline).collect();
    write_log_chunk_to(out, &chunk, false)
}

fn has_unclosed_code_fence(text: &str) -> bool {
    let mut in_fence = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
        }
    }
    in_fence
}

fn write_log_chunk_to<W: Write>(out: &mut W, chunk: &str, raw: bool) -> Result<()> {
    let output = if raw {
        chunk.to_string()
    } else {
        render_markdown(chunk)
    };
    out.write_all(output.as_bytes())?;
    out.flush()?;
    Ok(())
}

fn tail_lines(content: &str, max_lines: usize) -> String {
    if max_lines == 0 || content.is_empty() {
        return String::new();
    }
    let lines: Vec<&str> = content.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
}

fn tail_lines_with_newline(content: &str, max_lines: usize) -> String {
    let mut joined = tail_lines(content, max_lines);
    if content.ends_with('\n') && !joined.is_empty() {
        joined.push('\n');
    }
    joined
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::generate_sortable_id;
    use std::path::PathBuf;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let dir = std::env::temp_dir()
                .join(format!("saisonnier-logs-test-{}", generate_sortable_id()));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sample_receipt(store: &VignobleStore, run_id: &str, status: RunStatus) -> RunReceipt {
        RunReceipt {
            prompt_file: store.prompt_path(run_id),
            log_path: store.log_path(run_id),
            session_path: store.session_path(run_id),
            pid: Some(std::process::id()),
            ..RunReceipt::sample_for_test(
                run_id,
                "syrah",
                &format!("saisonnier/{}", run_id),
                status,
            )
        }
    }

    #[test]
    fn test_has_unclosed_code_fence_tracks_opening_and_closing_fences() {
        assert!(!has_unclosed_code_fence("plain text\nno fences\n"));
        assert!(has_unclosed_code_fence("intro\n```rust\nlet x = 1;\n"));
        assert!(!has_unclosed_code_fence(
            "intro\n```rust\nlet x = 1;\n```\noutro\n"
        ));
        assert!(has_unclosed_code_fence(
            "```\nfirst block\n```\n  ```sh\nsecond unclosed\n"
        ));
    }

    #[test]
    fn test_flush_ready_markdown_buffers_incomplete_lines_and_unclosed_fences() {
        let mut out = Vec::new();

        // Incomplete line without newline is kept buffered when not raw/forced.
        let mut pending = "partial line without newline".to_string();
        flush_ready_markdown_to(&mut out, &mut pending, false, false).unwrap();
        assert_eq!(pending, "partial line without newline");
        assert!(out.is_empty());

        // Complete lines inside an unclosed code fence stay buffered until fence closes.
        let mut fenced = "```rust\nfn main() {}\n".to_string();
        flush_ready_markdown_to(&mut out, &mut fenced, false, false).unwrap();
        assert_eq!(fenced, "```rust\nfn main() {}\n");
        assert!(out.is_empty());

        // Once the closing fence and newline arrive, complete lines flush and trailing partial stays.
        fenced.push_str("```\ntrailing partial");
        flush_ready_markdown_to(&mut out, &mut fenced, false, false).unwrap();
        assert_eq!(fenced, "trailing partial");

        // force_all flushes remaining partial content.
        flush_ready_markdown_to(&mut out, &mut fenced, false, true).unwrap();
        assert!(fenced.is_empty());

        // raw mode flushes immediately even without a trailing newline.
        let mut raw_buf = "raw partial".to_string();
        flush_ready_markdown_to(&mut out, &mut raw_buf, true, false).unwrap();
        assert!(raw_buf.is_empty());
    }

    #[test]
    fn test_format_session_jsonl_parses_assistant_text_and_tool_calls() {
        let jsonl = r#"
{"type":"session","version":3,"id":"s1","timestamp":"2026-11-29T00:00:00Z","cwd":"/repo"}
{"type":"model_change","provider":"ai","modelId":"sonnet"}
{"type":"message","message":{"role":"system","content":"system instructions"}}
{"type":"message","message":{"role":"user","content":[{"type":"text","text":"Fix the bug"}]}}
{"type":"message","message":{"role":"assistant","content":[{"type":"thinking","thinking":"internal thought"},{"type":"toolCall","id":"c1","name":"bash","arguments":{"command":"git status && cargo test","timeout":30}},{"type":"text","text":""}]}}
{"type":"custom","customType":"trace","data":{}}
{"type":"message","message":{"role":"toolResult","content":[{"type":"text","text":"test result: ok"}]}}
{"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","id":"c2","name":"read","arguments":{"limit":100,"offset":1,"path":"crates/saisonnier/src/commands/logs.rs"}},{"type":"toolCall","id":"c3","name":"edit","arguments":{"edits":[{"oldText":"a","newText":"b"}],"path":"crates/saisonnier/src/commands/logs.rs"}},{"type":"toolCall","id":"c4","name":"write","arguments":{"content":"full file body\nline 2","path":"crates/saisonnier/src/commands/inspect.rs"}}]}}
not valid json line
{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"Updated `logs.rs` and `inspect.rs`.\nAll tests pass."}]}}
"#;

        let formatted = format_session_jsonl(jsonl);
        assert_eq!(
            formatted,
            concat!(
                "[bash] git status && cargo test\n",
                "[read] crates/saisonnier/src/commands/logs.rs\n",
                "[edit] crates/saisonnier/src/commands/logs.rs\n",
                "[write] crates/saisonnier/src/commands/inspect.rs\n",
                "Updated `logs.rs` and `inspect.rs`.\n",
                "All tests pass.\n",
            )
        );
    }

    #[test]
    fn test_format_session_jsonl_line_formats_assistant_error_message() {
        let empty = r#"{"type":"message","message":{"role":"assistant","content":[],"stopReason":"error","errorMessage":"API key auth failed"}}"#;
        assert_eq!(format_session_jsonl_line(empty), "API key auth failed\n");
        let top_level = r#"{"role":"assistant","content":[],"errorMessage":"boom"}"#;
        assert_eq!(format_session_jsonl_line(top_level), "boom\n");
        let with_text = r#"{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"partial"}],"errorMessage":"boom"}}"#;
        assert_eq!(format_session_jsonl_line(with_text), "partial\n");
    }

    #[test]
    fn test_format_session_jsonl_line_handles_diverse_tool_argument_shapes() {
        // Multiline bash command is collapsed onto a single line.
        let multiline_cmd = r#"{"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","name":"bash","arguments":{"command":"echo one\n  echo two\n"}}]}}"#;
        assert_eq!(
            format_session_jsonl_line(multiline_cmd),
            "[bash] echo one echo two\n"
        );

        // `tool_use` with `input` and `filePath` is supported.
        let claude_tool = r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","name":"plan_reviewer_submit_plan","input":{"filePath":"/tmp/plan.md"}}]}}"#;
        assert_eq!(
            format_session_jsonl_line(claude_tool),
            "[plan_reviewer_submit_plan] /tmp/plan.md\n"
        );

        // Stringified JSON arguments and tool with no arguments.
        let string_args = r#"{"role":"assistant","content":[{"type":"toolCall","name":"web_search","arguments":"{\"query\":\"rust serde_json\"}"},{"type":"toolCall","name":"trajectory_status","arguments":{}}]}"#;
        assert_eq!(
            format_session_jsonl_line(string_args),
            "[web_search] rust serde_json\n[trajectory_status]\n"
        );

        // Subagent tool calls format with `[subagent:<agent>] <label-or-task>` or `[subagent] <action> <id>`.
        let subagent_calls = concat!(
            r#"{"type":"message","message":{"role":"assistant","content":["#,
            r#"{"type":"toolCall","name":"subagent","arguments":{"agent":"worker","label":"Implement SSH SIGINT & log detach","task":"Raw prompt text that should not override label"}},"#,
            r#"{"type":"toolCall","name":"subagent","arguments":{"agent":"oracle","task":"Review the plan\nand check edge cases"}},"#,
            r#"{"type":"toolCall","name":"subagent","arguments":{"action":"status","id":"2576be65"}},"#,
            r#"{"type":"toolCall","name":"subagent","arguments":{"action":"list"}},"#,
            r#"{"type":"tool_use","name":"Task","input":{"subagent_type":"Explore","description":"Find session log handlers","prompt":"Search crates/saisonnier"}},"#,
            r#"{"type":"tool_use","name":"Agent","input":{"description":"Run check","prompt":"cargo check"}}"#,
            r#"]}}"#,
        );
        assert_eq!(
            format_session_jsonl_line(subagent_calls),
            concat!(
                "[subagent:worker] Implement SSH SIGINT & log detach\n",
                "[subagent:oracle] Review the plan and check edge cases\n",
                "[subagent] status 2576be65\n",
                "[subagent] list\n",
                "[subagent:Explore] Find session log handlers\n",
                "[subagent:agent] Run check\n",
            )
        );
    }

    #[test]
    fn test_stream_run_logs_tails_lines_and_inspect_reads_live_session() {
        let tmp = TestDir::new();
        let store = VignobleStore::from_git_common_dir(tmp.path());
        store.ensure_dirs().unwrap();

        let run_id = "20261129-010000-tail01";
        let receipt = sample_receipt(&store, run_id, RunStatus::Running);
        // Simulate `pi -p` in progress: `.log` is 0 bytes, `.session.jsonl` has multiple events.
        fs::write(&receipt.log_path, "").unwrap();
        fs::write(
            &receipt.session_path,
            concat!(
                r#"{"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","name":"bash","arguments":{"command":"cargo check"}}]}}"#,
                "\n",
                r#"{"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","name":"read","arguments":{"path":"src/lib.rs"}}]}}"#,
                "\n",
                r#"{"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","name":"edit","arguments":{"path":"src/lib.rs","edits":[]}}]}}"#,
                "\n",
                r#"{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"Finished editing src/lib.rs"}]}}"#,
                "\n",
            ),
        )
        .unwrap();
        store.write_receipt(&receipt).unwrap();

        let config = EffectiveConfig::default();

        // `--lines 2` returns only the last two lines of formatted session output.
        let args = LogsArgs {
            run_id: run_id.to_string(),
            turn: None,
            follow: false,
            lines: Some(2),
            raw: true,
            parcelle: None,
        };
        let mut out = Vec::new();
        stream_run_logs(
            &store,
            &config,
            &receipt,
            &args,
            &mut out,
            Duration::from_millis(10),
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "[edit] src/lib.rs\nFinished editing src/lib.rs\n"
        );

        // `read_inspect_log_tail` reads from `.session.jsonl` while `.log` is empty.
        let inspect_tail = read_inspect_log_tail(&config, &receipt, 3).unwrap();
        assert_eq!(
            inspect_tail,
            "[read] src/lib.rs\n[edit] src/lib.rs\nFinished editing src/lib.rs"
        );

        // Once the run completes and `.log` is populated (e.g. raw tmux TUI capture or hook stdout),
        // non-empty formatted `.session.jsonl` turns still take precedence over `.log`.
        let mut completed = receipt.clone();
        completed.status = RunStatus::Completed;
        fs::write(&completed.log_path, "Raw tmux TUI footer line\n").unwrap();
        assert_eq!(
            read_effective_log_content(&config, &completed).unwrap(),
            concat!(
                "[bash] cargo check\n",
                "[read] src/lib.rs\n",
                "[edit] src/lib.rs\n",
                "Finished editing src/lib.rs\n",
            )
        );
        let mut completed_out = Vec::new();
        stream_run_logs(
            &store,
            &config,
            &completed,
            &args,
            &mut completed_out,
            Duration::from_millis(10),
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(completed_out).unwrap(),
            "[edit] src/lib.rs\nFinished editing src/lib.rs\n"
        );

        // When `.session.jsonl` is absent or produces no formatted turns, `.log` is used as fallback.
        fs::write(&completed.session_path, r#"{"type":"session","id":"s1"}"#).unwrap();
        assert_eq!(
            read_effective_log_content(&config, &completed).unwrap(),
            "Raw tmux TUI footer line\n"
        );
        let mut fallback_out = Vec::new();
        stream_run_logs(
            &store,
            &config,
            &completed,
            &LogsArgs {
                lines: None,
                ..args
            },
            &mut fallback_out,
            Duration::from_millis(10),
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(fallback_out).unwrap(),
            "Raw tmux TUI footer line\n"
        );
    }

    #[test]
    fn test_stream_run_logs_follow_streams_live_jsonl_without_duplicating_final_log() {
        let tmp = TestDir::new();
        let store = VignobleStore::from_git_common_dir(tmp.path());
        store.ensure_dirs().unwrap();
        let config = EffectiveConfig::default();

        let run_id = "20261129-010001-follow";
        let receipt = sample_receipt(&store, run_id, RunStatus::Running);
        fs::write(&receipt.log_path, "").unwrap();
        fs::write(
            &receipt.session_path,
            concat!(
                r#"{"type":"session","version":3,"id":"s1"}"#,
                "\n",
                r#"{"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","name":"read","arguments":{"path":"Cargo.toml"}}]}}"#,
                "\n",
            ),
        )
        .unwrap();
        store.write_receipt(&receipt).unwrap();

        let store_for_thread = store.clone();
        let receipt_for_thread = receipt.clone();
        let writer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(30));
            let mut f = fs::OpenOptions::new()
                .append(true)
                .open(&receipt_for_thread.session_path)
                .unwrap();
            // Write first half of a JSONL line without newline to test partial-line buffering.
            write!(
                f,
                r#"{{"type":"message","message":{{"role":"assistant","content":[{{"type":"toolCall","name":"bash""#
            )
            .unwrap();
            f.flush().unwrap();

            thread::sleep(Duration::from_millis(30));
            // Complete the JSONL line and launch a child subagent.
            writeln!(f, r#","arguments":{{"command":"cargo test"}}}}]}}}}"#).unwrap();
            writeln!(
                f,
                r#"{{"type":"message","message":{{"role":"assistant","content":[{{"type":"toolCall","id":"sub_1","name":"subagent","arguments":{{"agent":"worker","label":"Stream child events","task":"Run child steps"}}}}]}}}}"#
            )
            .unwrap();
            f.flush().unwrap();

            // Simulate child subagent writing live events while parent `.session.jsonl` waits.
            thread::sleep(Duration::from_millis(30));
            let companion_jsonl = store_for_thread
                .session_companion_dir(&receipt_for_thread.run_id)
                .join("worker-1/run-0/session.jsonl");
            fs::create_dir_all(companion_jsonl.parent().unwrap()).unwrap();
            let mut cf = fs::File::create(&companion_jsonl).unwrap();
            writeln!(
                cf,
                r#"{{"type":"message","message":{{"role":"assistant","content":[{{"type":"toolCall","name":"edit","arguments":{{"path":"src/lib.rs"}}}}]}}}}"#
            )
            .unwrap();
            cf.flush().unwrap();

            thread::sleep(Duration::from_millis(30));
            writeln!(
                cf,
                r#"{{"type":"message","message":{{"role":"assistant","content":[{{"type":"text","text":"Child subagent finished."}}]}}}}"#
            )
            .unwrap();
            cf.flush().unwrap();

            // Append parent toolResult and final assistant message.
            writeln!(
                f,
                r#"{{"type":"message","message":{{"role":"toolResult","toolCallId":"sub_1","toolName":"subagent","content":[{{"type":"text","text":"Completed worker-1/run-0/session.jsonl"}}]}}}}"#
            )
            .unwrap();
            writeln!(
                f,
                r#"{{"type":"message","message":{{"role":"assistant","content":[{{"type":"text","text":"All tests passed."}}]}}}}"#
            )
            .unwrap();
            f.flush().unwrap();

            // Simulate `pi -p` flushing the final assistant message to `.log` right before exit.
            fs::write(&receipt_for_thread.log_path, "All tests passed.\n").unwrap();

            let mut done = store_for_thread
                .read_receipt(&receipt_for_thread.run_id)
                .unwrap();
            done.status = RunStatus::Completed;
            done.finished_at = Some("2026-11-29T00:00:05Z".to_string());
            store_for_thread.write_receipt(&done).unwrap();
        });

        let args = LogsArgs {
            run_id: run_id.to_string(),
            turn: None,
            follow: true,
            lines: None,
            raw: true,
            parcelle: None,
        };
        let mut out = Vec::new();
        stream_run_logs(
            &store,
            &config,
            &receipt,
            &args,
            &mut out,
            Duration::from_millis(10),
        )
        .unwrap();
        writer.join().unwrap();

        let output = String::from_utf8(out).unwrap();
        assert_eq!(
            output,
            concat!(
                "[read] Cargo.toml\n",
                "[bash] cargo test\n",
                "[subagent:worker] Stream child events\n",
                "  [edit] src/lib.rs\n",
                "  Child subagent finished.\n",
                "All tests passed.\n",
            )
        );
        assert!(store.read_receipt(run_id).unwrap().seen);

        // Interrupting follow mode via SigintGuard performs a final read pass, force-flushes buffered output, and leaves the receipt Running.
        let sigint_run_id = "20261129-010002-sigint-follow";
        let sigint_receipt = sample_receipt(&store, sigint_run_id, RunStatus::Running);
        fs::write(&sigint_receipt.log_path, "initial line\n").unwrap();
        store.write_receipt(&sigint_receipt).unwrap();

        let sigint = SigintGuard::install();
        let cancel_handle = sigint.cancel_handle();
        let log_for_sigint = sigint_receipt.log_path.clone();
        let sigint_writer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(25));
            let mut f = fs::OpenOptions::new()
                .append(true)
                .open(&log_for_sigint)
                .unwrap();
            write!(f, "```rust\nlet x = 42;\ntrailing without newline").unwrap();
            f.flush().unwrap();
            cancel_handle.store(true, std::sync::atomic::Ordering::SeqCst);
        });

        let sigint_args = LogsArgs {
            run_id: sigint_run_id.to_string(),
            turn: None,
            follow: true,
            lines: None,
            raw: true,
            parcelle: None,
        };
        let expand_ctx = PathExpandContext::for_home(tmp.path());
        let mut sigint_out = Vec::new();
        stream_run_logs_with_sigint(
            &store,
            &config,
            &sigint_receipt,
            &sigint_args,
            &mut sigint_out,
            Duration::from_millis(50),
            &expand_ctx,
            Some(&sigint),
        )
        .unwrap();
        sigint_writer.join().unwrap();

        assert_eq!(
            String::from_utf8(sigint_out).unwrap(),
            "initial line\n```rust\nlet x = 42;\ntrailing without newline"
        );
        let after_sigint = store.read_receipt(sigint_run_id).unwrap();
        assert_eq!(after_sigint.status, RunStatus::Running);
        assert!(after_sigint.finished_at.is_none());
    }

    #[test]
    fn test_resolve_session_jsonl_path_prefers_receipt_session_path_and_resolves_session_file_globs(
    ) {
        let tmp = TestDir::new();
        let store = VignobleStore::from_git_common_dir(tmp.path());
        store.ensure_dirs().unwrap();

        let expand_ctx = PathExpandContext::for_home(tmp.path());
        let claude_projects = tmp.path().join(".claude").join("projects");
        let slug_dir = claude_projects.join("-Users-test-Projects-repo-syrah");
        fs::create_dir_all(&slug_dir).unwrap();

        let mut config = EffectiveConfig::default();
        let custom_profile = crate::config::ProfileConfig {
            session_file: Some(
                "${CLAUDE_CONFIG_DIR:-~/.claude}/projects/*/{session_id}.jsonl".to_string(),
            ),
            ..Default::default()
        };
        config
            .profiles
            .insert("custom-claude".to_string(), custom_profile);

        let mut receipt = sample_receipt(&store, "20261129-010002-claude01", RunStatus::Running);
        receipt.profile = "claude".to_string();

        // Neither session file exists yet.
        assert_eq!(
            resolve_session_jsonl_path_with_context(&config, &receipt, &expand_ctx),
            None
        );

        // Claude writes `<claude_projects>/<project-slug>/<session_id>.jsonl`.
        let claude_jsonl = slug_dir.join(format!("{}.jsonl", receipt.session_id));
        fs::write(&claude_jsonl, "{}\n").unwrap();
        assert_eq!(
            resolve_session_jsonl_path_with_context(&config, &receipt, &expand_ctx),
            Some(claude_jsonl.clone())
        );

        // Empty `session_id` does not match anything in `claude_projects`.
        let mut empty_sid = receipt.clone();
        empty_sid.session_id = "   ".to_string();
        assert_eq!(
            resolve_session_jsonl_path_with_context(&config, &empty_sid, &expand_ctx),
            None
        );

        // When `receipt.profile` is `"pi"`, it uses `{session_path}` and does not fall back to `claude_projects`.
        let mut pi_receipt = receipt.clone();
        pi_receipt.profile = "pi".to_string();
        assert_eq!(
            resolve_session_jsonl_path_with_context(&config, &pi_receipt, &expand_ctx),
            None
        );

        // Custom profile configured with `session_file` pattern resolves via the glob.
        let mut custom_receipt = receipt.clone();
        custom_receipt.profile = "custom-claude".to_string();
        assert_eq!(
            resolve_session_jsonl_path_with_context(&config, &custom_receipt, &expand_ctx),
            Some(claude_jsonl.clone())
        );

        // Unsafe `session_id` characters are rejected.
        let mut bad_sid = receipt.clone();
        bad_sid.session_id = "../outside".to_string();
        assert_eq!(
            resolve_session_jsonl_path_with_context(&config, &bad_sid, &expand_ctx),
            None
        );

        // Recursive `**` and multi-segment `*/*` patterns are rejected.
        assert_eq!(
            crate::agent::resolve_session_pattern(
                "${CLAUDE_CONFIG_DIR:-~/.claude}/projects/**/{session_id}.jsonl",
                &receipt,
                &expand_ctx,
            ),
            None
        );
        assert_eq!(
            crate::agent::resolve_session_pattern(
                "${CLAUDE_CONFIG_DIR:-~/.claude}/*/*/{session_id}.jsonl",
                &receipt,
                &expand_ctx,
            ),
            None
        );

        // When `receipt.session_path` exists on disk, it takes precedence.
        fs::write(&receipt.session_path, "{}\n").unwrap();
        assert_eq!(
            resolve_session_jsonl_path_with_context(&config, &receipt, &expand_ctx),
            Some(receipt.session_path.clone())
        );
    }

    #[test]
    fn test_stream_run_logs_follow_resolves_late_claude_session_jsonl() {
        let tmp = TestDir::new();
        let store = VignobleStore::from_git_common_dir(tmp.path());
        store.ensure_dirs().unwrap();
        let config = EffectiveConfig::default();

        let claude_config_dir = tmp.path().join("custom-claude");
        let expand_ctx = PathExpandContext::for_home(tmp.path())
            .with_env("CLAUDE_CONFIG_DIR", claude_config_dir.to_string_lossy());
        let slug_dir = claude_config_dir
            .join("projects")
            .join("-Users-test-Projects-repo-syrah");

        let run_id = "20261129-010003-claude-follow";
        let mut receipt = sample_receipt(&store, run_id, RunStatus::Running);
        receipt.profile = "claude".to_string();
        receipt.session_id = "00000000-0000-4000-8000-000000000099".to_string();
        fs::write(&receipt.log_path, "").unwrap();
        store.write_receipt(&receipt).unwrap();

        let claude_jsonl = slug_dir.join(format!("{}.jsonl", receipt.session_id));
        let claude_jsonl_for_thread = claude_jsonl.clone();
        let slug_dir_for_thread = slug_dir.clone();
        let store_for_thread = store.clone();
        let receipt_for_thread = receipt.clone();

        let writer = thread::spawn(move || {
            // Simulate Claude creating the project dir and `.jsonl` file after `logs -f` already started polling.
            thread::sleep(Duration::from_millis(30));
            fs::create_dir_all(&slug_dir_for_thread).unwrap();
            let mut f = fs::File::create(&claude_jsonl_for_thread).unwrap();
            writeln!(
                f,
                r#"{{"type":"assistant","message":{{"role":"assistant","content":[{{"type":"tool_use","name":"Bash","input":{{"command":"cargo check"}}}}]}}}}"#
            )
            .unwrap();
            f.flush().unwrap();

            thread::sleep(Duration::from_millis(30));
            writeln!(
                f,
                r#"{{"type":"assistant","message":{{"role":"assistant","content":[{{"type":"text","text":"Claude check finished."}}]}}}}"#
            )
            .unwrap();
            f.flush().unwrap();

            fs::write(&receipt_for_thread.log_path, "Claude check finished.\n").unwrap();

            let mut done = store_for_thread
                .read_receipt(&receipt_for_thread.run_id)
                .unwrap();
            done.status = RunStatus::Completed;
            done.finished_at = Some("2026-11-29T00:00:06Z".to_string());
            store_for_thread.write_receipt(&done).unwrap();
        });

        let args = LogsArgs {
            run_id: run_id.to_string(),
            turn: None,
            follow: true,
            lines: None,
            raw: true,
            parcelle: None,
        };
        let mut out = Vec::new();
        stream_run_logs_with_context(
            &store,
            &config,
            &receipt,
            &args,
            &mut out,
            Duration::from_millis(10),
            &expand_ctx,
        )
        .unwrap();
        writer.join().unwrap();

        assert_eq!(
            String::from_utf8(out).unwrap(),
            "[Bash] cargo check\nClaude check finished.\n"
        );
        assert_eq!(
            read_inspect_log_tail_with_context(&config, &receipt, 2, &expand_ctx).unwrap(),
            "[Bash] cargo check\nClaude check finished."
        );
    }

    #[test]
    fn test_stream_run_logs_follow_reconciles_crashed_tmux_and_dead_pid() {
        let tmp = TestDir::new();
        let store = VignobleStore::from_git_common_dir(tmp.path());
        store.ensure_dirs().unwrap();
        let config = EffectiveConfig::default();

        // 1. Crashed tmux session during `--follow` flushes remaining lines, marks receipt `Crashed`, and exits.
        let tmux_run_id = "20261129-010004-crashed-tmux";
        let mut tmux_receipt = sample_receipt(&store, tmux_run_id, RunStatus::Running);
        tmux_receipt.tmux_session = "nonexistent-saisonnier-logs-test-session/syrah".to_string();
        tmux_receipt.pid = None;
        fs::write(&tmux_receipt.log_path, "").unwrap();
        fs::write(
            &tmux_receipt.session_path,
            r#"{"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","name":"bash","arguments":{"command":"cargo build"}}]}}
"#,
        )
        .unwrap();
        store.write_receipt(&tmux_receipt).unwrap();

        let args = LogsArgs {
            run_id: tmux_run_id.to_string(),
            turn: None,
            follow: true,
            lines: None,
            raw: true,
            parcelle: None,
        };
        let mut out = Vec::new();
        stream_run_logs(
            &store,
            &config,
            &tmux_receipt,
            &args,
            &mut out,
            Duration::from_millis(10),
        )
        .unwrap();

        assert_eq!(String::from_utf8(out).unwrap(), "[bash] cargo build\n");
        let reconciled_tmux = store.read_receipt(tmux_run_id).unwrap();
        assert_eq!(reconciled_tmux.status, RunStatus::Crashed);
        assert!(reconciled_tmux.finished_at.is_some());
        assert_eq!(
            reconciled_tmux.summary.as_deref(),
            Some("tmux session terminated unexpectedly")
        );
        assert!(reconciled_tmux.seen);

        // 2. Inline worker process terminating unexpectedly mid-follow reconciles to `Crashed` and exits.
        let mut child = std::process::Command::new("sleep")
            .arg("0.05")
            .spawn()
            .unwrap();
        let pid_run_id = "20261129-010005-crashed-pid";
        let mut pid_receipt = sample_receipt(&store, pid_run_id, RunStatus::Running);
        pid_receipt.tmux_session = String::new();
        pid_receipt.pid = Some(child.id());
        fs::write(&pid_receipt.log_path, "worker started\n").unwrap();
        store.write_receipt(&pid_receipt).unwrap();

        let waiter = thread::spawn(move || {
            let _ = child.wait();
        });

        let pid_args = LogsArgs {
            run_id: pid_run_id.to_string(),
            turn: None,
            follow: true,
            lines: None,
            raw: true,
            parcelle: None,
        };
        let mut pid_out = Vec::new();
        stream_run_logs(
            &store,
            &config,
            &pid_receipt,
            &pid_args,
            &mut pid_out,
            Duration::from_millis(10),
        )
        .unwrap();
        waiter.join().unwrap();

        assert_eq!(String::from_utf8(pid_out).unwrap(), "worker started\n");
        let reconciled_pid = store.read_receipt(pid_run_id).unwrap();
        assert_eq!(reconciled_pid.status, RunStatus::Crashed);
        assert!(reconciled_pid.finished_at.is_some());
        assert_eq!(
            reconciled_pid.summary.as_deref(),
            Some("inline worker process terminated unexpectedly")
        );
        assert!(reconciled_pid.seen);
    }

    #[test]
    fn test_diff_scrollback_suffix_extracts_new_lines_without_duplicating_prefix() {
        assert_eq!(diff_scrollback_suffix("", "line 1\n"), "line 1\n");
        assert_eq!(diff_scrollback_suffix("line 1\n", "line 1\n"), "");
        assert_eq!(
            diff_scrollback_suffix("line 1\n", "line 1\nline 2\n"),
            "line 2\n"
        );
        assert_eq!(
            diff_scrollback_suffix("line 1\n\n", "line 1\nline 2\n"),
            "line 2\n"
        );
    }

    #[test]
    fn test_codex_and_opencode_logs_sync_minted_session_id_and_read_post_completion_session_jsonl()
    {
        let tmp = TestDir::new();
        let store = VignobleStore::from_git_common_dir(tmp.path());
        store.ensure_dirs().unwrap();
        let config = EffectiveConfig::default();

        // 1. Codex run where stdout was redirected to `.session.jsonl` and `.log` contains stderr warnings.
        let codex_run_id = "20261129-020000-codex01";
        let mut codex_receipt = sample_receipt(&store, codex_run_id, RunStatus::Completed);
        codex_receipt.profile = "codex".to_string();
        fs::write(&codex_receipt.log_path, "WARN: MCP server stderr warning\n").unwrap();
        fs::write(
            &codex_receipt.session_path,
            concat!(
                r#"{"type":"thread.started","thread_id":"019c9999-1111-7000-8000-000000000042"}"#,
                "\n",
                r#"{"type":"item.completed","item":{"id":"item_1","type":"command_execution","command":"cargo check","exit_code":0}}"#,
                "\n",
                r#"{"type":"item.completed","item":{"id":"item_2","type":"agent_message","text":"Codex run finished."}}"#,
                "\n",
            ),
        )
        .unwrap();
        store.write_receipt(&codex_receipt).unwrap();

        let args = LogsArgs {
            run_id: codex_run_id.to_string(),
            turn: None,
            follow: false,
            lines: None,
            raw: true,
            parcelle: None,
        };
        let mut out = Vec::new();
        stream_run_logs(
            &store,
            &config,
            &codex_receipt,
            &args,
            &mut out,
            Duration::from_millis(10),
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "[bash] cargo check\nCodex run finished.\n"
        );
        assert_eq!(
            store.read_receipt(codex_run_id).unwrap().session_id,
            "019c9999-1111-7000-8000-000000000042"
        );
        assert_eq!(
            read_effective_log_content(&config, &codex_receipt).unwrap(),
            "[bash] cargo check\nCodex run finished.\n"
        );

        // 2. OpenCode run with `sessionID` in JSONL (later sub-agent `sessionID` does not overwrite primary).
        let opencode_run_id = "20261129-020001-opencode01";
        let mut opencode_receipt = sample_receipt(&store, opencode_run_id, RunStatus::Completed);
        opencode_receipt.profile = "opencode".to_string();
        fs::write(&opencode_receipt.log_path, "stderr info line\n").unwrap();
        fs::write(
            &opencode_receipt.session_path,
            concat!(
                r#"{"type":"tool_use","sessionID":"ses_opencode_777","part":{"type":"tool","tool":"bash","state":{"input":{"command":"cargo test"}}}}"#,
                "\n",
                r#"{"type":"text","sessionID":"ses_subagent_999","part":{"type":"text","text":"OpenCode run finished."}}"#,
                "\n",
            ),
        )
        .unwrap();
        store.write_receipt(&opencode_receipt).unwrap();

        let oc_args = LogsArgs {
            run_id: opencode_run_id.to_string(),
            turn: None,
            follow: false,
            lines: None,
            raw: true,
            parcelle: None,
        };
        let mut oc_out = Vec::new();
        stream_run_logs(
            &store,
            &config,
            &opencode_receipt,
            &oc_args,
            &mut oc_out,
            Duration::from_millis(10),
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(oc_out).unwrap(),
            "[bash] cargo test\nOpenCode run finished.\n"
        );
        assert_eq!(
            store.read_receipt(opencode_run_id).unwrap().session_id,
            "ses_opencode_777"
        );
    }

    #[test]
    fn test_resolve_turn_and_per_turn_log_isolation() {
        let tmp = TestDir::new();
        let store = VignobleStore::from_git_common_dir(tmp.path());
        store.ensure_dirs().unwrap();
        let config = EffectiveConfig::default();

        let run_id = "20261204-010000-turn1";
        let turn2_id = "20261204-020000-turn2";
        let mut receipt = sample_receipt(&store, run_id, RunStatus::Running);
        receipt.ensure_initial_turn_recorded();
        receipt.turns[0].status = RunStatus::Completed;
        receipt.turns[0].finished_at = Some("2026-12-04T01:01:00Z".to_string());
        receipt.turns.push(RunTurn {
            turn_id: turn2_id.to_string(),
            task_id: "20261204-020000-task2".to_string(),
            kind: crate::store::TurnKind::Send,
            cep: "syrah".to_string(),
            parcelle: None,
            host_key: None,
            repo_key: None,
            model: None,
            prompt_file: store.prompt_path(turn2_id),
            log_path: store.log_path(turn2_id),
            start_sha: receipt.start_sha.clone(),
            end_sha: None,
            started_at: "2026-12-04T02:00:00Z".to_string(),
            finished_at: None,
            exit_code: None,
            status: RunStatus::Running,
            summary: None,
        });
        receipt.log_path = store.log_path(turn2_id);

        fs::write(store.log_path(run_id), "Turn 1 stdout log\n").unwrap();
        fs::write(store.log_path(turn2_id), "Turn 2 stdout log\n").unwrap();
        fs::write(
            &receipt.session_path,
            concat!(
                r#"{"type":"session","id":"s1"}"#,
                "\n",
                r#"{"type":"message","message":{"role":"user","content":"Turn 1"}}"#,
                "\n",
                r#"{"type":"message","message":{"role":"assistant","content":[{"type":"tool_use","id":"tu1","name":"Bash","input":{"command":"ls"}}]}}"#,
                "\n",
                r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"tu1","content":"file.txt"}]}}"#,
                "\n",
                r#"{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"Session JSONL turn 1"}]}}"#,
                "\n",
                r#"{"type":"message","message":{"role":"user","content":"Turn 2"}}"#,
                "\n",
                r#"{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"Session JSONL turn 2"}]}}"#,
                "\n",
            ),
        )
        .unwrap();
        store.write_receipt(&receipt).unwrap();

        let turns = receipt.effective_turns();

        // 1-based index resolution (1 and 2).
        let (idx1, t1) = resolve_turn(&turns, "1").unwrap();
        assert_eq!(idx1, 0);
        assert_eq!(t1.turn_id, run_id);
        let (idx2, t2) = resolve_turn(&turns, "2").unwrap();
        assert_eq!(idx2, 1);
        assert_eq!(t2.turn_id, turn2_id);

        // Turn ID prefix resolution (including numeric date prefix > turns.len()).
        let (idx_prefix, t_prefix) = resolve_turn(&turns, "20261204-02").unwrap();
        assert_eq!(idx_prefix, 1);
        assert_eq!(t_prefix.turn_id, turn2_id);

        let mut numeric_turns = turns.clone();
        numeric_turns[1].turn_id = "20261205".to_string();
        let (idx_num_prefix, _) = resolve_turn(&numeric_turns, "20261205").unwrap();
        assert_eq!(idx_num_prefix, 1);

        // Out-of-range and ambiguity errors.
        assert!(resolve_turn(&turns, "0")
            .unwrap_err()
            .to_string()
            .contains("out of range"));
        assert!(resolve_turn(&turns, "3")
            .unwrap_err()
            .to_string()
            .contains("out of range"));
        assert!(resolve_turn(&turns, "20261204")
            .unwrap_err()
            .to_string()
            .contains("ambiguous"));
        assert!(resolve_turn(&turns, "nonexistent")
            .unwrap_err()
            .to_string()
            .contains("No turn found matching 'nonexistent'"));

        // Per-turn log content reads each turn's dedicated .log without being overridden by full-session .session.jsonl.
        assert_eq!(
            read_turn_log_content(&config, &receipt, 0, &turns[0]).unwrap(),
            "Turn 1 stdout log\n"
        );
        assert_eq!(
            read_turn_log_content(&config, &receipt, 1, &turns[1]).unwrap(),
            "Turn 2 stdout log\n"
        );

        // `logs --follow --turn 1` while Turn 2 is Running prints Turn 1's finished log and returns immediately.
        let mut out_t1 = Vec::new();
        stream_run_logs(
            &store,
            &config,
            &receipt,
            &LogsArgs {
                run_id: run_id.to_string(),
                turn: Some("1".to_string()),
                follow: true,
                lines: None,
                raw: true,
                parcelle: None,
            },
            &mut out_t1,
            Duration::from_millis(10),
        )
        .unwrap();
        assert_eq!(String::from_utf8(out_t1).unwrap(), "Turn 1 stdout log\n");

        // When per-turn .log files are empty, `read_turn_log_content` slices `.session.jsonl` by turn
        // and does not split Turn 1 at Claude Code `role: "user"` tool_result messages.
        fs::write(store.log_path(run_id), "").unwrap();
        fs::write(store.log_path(turn2_id), "").unwrap();
        let turn1_sliced = read_turn_log_content(&config, &receipt, 0, &turns[0]).unwrap();
        assert_eq!(turn1_sliced, "[Bash] ls\nSession JSONL turn 1\n");
        assert_eq!(
            read_turn_log_content(&config, &receipt, 1, &turns[1]).unwrap(),
            "Session JSONL turn 2\n"
        );

        // `logs --follow --turn 2` on the active turn with an empty turn2.log skips Turn 1's
        // `.session.jsonl` lines and emits only Turn 2's session output.
        receipt.pid = Some(999_999_999);
        store.write_receipt(&receipt).unwrap();
        let mut out_t2_follow = Vec::new();
        stream_run_logs(
            &store,
            &config,
            &receipt,
            &LogsArgs {
                run_id: run_id.to_string(),
                turn: Some("2".to_string()),
                follow: true,
                lines: None,
                raw: true,
                parcelle: None,
            },
            &mut out_t2_follow,
            Duration::from_millis(10),
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(out_t2_follow).unwrap(),
            "Session JSONL turn 2\n"
        );

        // Parcelle forwarding includes `--turn`.
        assert_eq!(
            build_forwarded_logs_args(&LogsArgs {
                run_id: run_id.to_string(),
                turn: Some("2".to_string()),
                follow: true,
                lines: Some(25),
                raw: true,
                parcelle: Some("remote".to_string()),
            }),
            vec!["logs", run_id, "--turn", "2", "--follow", "--lines", "25", "--raw"]
        );
    }

    #[test]
    fn test_logs_turn_after_failed_turn_without_formatted_output_uses_session_jsonl() {
        let tmp = TestDir::new();
        let store = VignobleStore::from_git_common_dir(tmp.path());
        store.ensure_dirs().unwrap();
        let config = EffectiveConfig::default();

        let run_id = "20261205-010000-retry1";
        let turn2_id = "20261205-020000-retry2";
        let mut receipt = sample_receipt(&store, run_id, RunStatus::Running);
        receipt.ensure_initial_turn_recorded();
        receipt.turns[0].status = RunStatus::Failed;
        receipt.turns.push(RunTurn {
            turn_id: turn2_id.to_string(),
            task_id: "20261205-020000-task2".to_string(),
            kind: crate::store::TurnKind::Send,
            cep: "syrah".to_string(),
            parcelle: None,
            host_key: None,
            repo_key: None,
            model: None,
            prompt_file: store.prompt_path(turn2_id),
            log_path: store.log_path(turn2_id),
            start_sha: receipt.start_sha.clone(),
            end_sha: None,
            started_at: "2026-12-05T02:00:00Z".to_string(),
            finished_at: None,
            exit_code: None,
            status: RunStatus::Running,
            summary: None,
        });
        receipt.log_path = store.log_path(turn2_id);
        receipt.pid = Some(999_999_999);
        fs::write(store.log_path(run_id), "").unwrap();
        fs::write(
            store.log_path(turn2_id),
            "MCP: Failed to connect to server\n",
        )
        .unwrap();
        fs::write(
            &receipt.session_path,
            concat!(
                r#"{"type":"session","id":"s1"}"#,
                "\n",
                r#"{"type":"message","message":{"role":"user","content":"first"}}"#,
                "\n",
                r#"{"type":"message","message":{"role":"assistant","content":[],"stopReason":"error","errorMessage":"API key auth failed"}}"#,
                "\n",
                r#"{"type":"message","message":{"role":"user","content":"retry"}}"#,
                "\n",
                r#"{"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","id":"c1","name":"bash","arguments":{"command":"ls"}}]}}"#,
                "\n",
                r#"{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"Retry done"}]}}"#,
                "\n",
            ),
        )
        .unwrap();
        store.write_receipt(&receipt).unwrap();

        let run = |turn: &str, follow: bool| {
            let mut out = Vec::new();
            stream_run_logs(
                &store,
                &config,
                &receipt,
                &LogsArgs {
                    run_id: run_id.to_string(),
                    turn: Some(turn.to_string()),
                    follow,
                    lines: None,
                    raw: true,
                    parcelle: None,
                },
                &mut out,
                Duration::from_millis(10),
            )
            .unwrap();
            String::from_utf8(out).unwrap()
        };

        assert_eq!(run("1", false), "API key auth failed\n");
        assert_eq!(run("2", false), "[bash] ls\nRetry done\n");
        assert_eq!(run("2", true), "[bash] ls\nRetry done\n");
    }
}
