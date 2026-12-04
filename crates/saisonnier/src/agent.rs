use crate::{
    config::{CommandSpec, EffectiveConfig},
    store::RunReceipt,
};
use cli_core::config::PathExpandContext;
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};

pub fn is_safe_session_id(raw: &str) -> bool {
    let trimmed = raw.trim();
    !trimmed.is_empty()
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn profile_redirects_stdout_to_session(config: &EffectiveConfig, profile_name: &str) -> bool {
    let Some(CommandSpec::Shell(script)) = config
        .profiles
        .get(profile_name)
        .and_then(|p| p.run.as_ref())
    else {
        return false;
    };
    script.contains('>')
        && (script.contains("SAISONNIER_SESSION_PATH") || script.contains("{session_path}"))
}

pub fn resolve_session_jsonl_path(
    config: &EffectiveConfig,
    receipt: &RunReceipt,
) -> Option<PathBuf> {
    if let Ok(expand_ctx) = PathExpandContext::from_env() {
        return resolve_session_jsonl_path_with_context(config, receipt, &expand_ctx);
    }
    receipt
        .session_path
        .is_file()
        .then(|| receipt.session_path.clone())
}

pub fn resolve_session_jsonl_path_with_context(
    config: &EffectiveConfig,
    receipt: &RunReceipt,
    expand_ctx: &PathExpandContext,
) -> Option<PathBuf> {
    let local_meta = fs::metadata(&receipt.session_path)
        .ok()
        .filter(|m| m.is_file());
    let pattern = config
        .profiles
        .get(&receipt.profile)
        .and_then(|p| p.session_file.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if let Some(pat) = pattern {
        if pat != "{session_path}" {
            if let Some(external_path) = resolve_session_pattern(pat, receipt, expand_ctx) {
                let Some(ref local) = local_meta else {
                    return Some(external_path);
                };
                if let Ok(ext) = fs::metadata(&external_path) {
                    let ext_len = ext.len();
                    let local_len = local.len();
                    if ext_len != local_len {
                        return if ext_len > local_len {
                            Some(external_path)
                        } else {
                            Some(receipt.session_path.clone())
                        };
                    }
                    let ext_mtime = ext.modified().ok();
                    let local_mtime = local.modified().ok();
                    if local_mtime > ext_mtime
                        || (local_mtime == ext_mtime
                            && receipt.continue_from.is_none()
                            && receipt.turns.len() <= 1)
                    {
                        return Some(receipt.session_path.clone());
                    }
                }
                return Some(external_path);
            }
        }
    }

    if local_meta.is_some() {
        return Some(receipt.session_path.clone());
    }
    let pat = pattern?;
    resolve_session_pattern(pat, receipt, expand_ctx)
}

pub fn encode_claude_project_slug(path: &Path) -> String {
    path.to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

pub fn copy_or_migrate_session_for_continuation(
    config: &EffectiveConfig,
    parent: &RunReceipt,
    new_session_path: &Path,
    new_worktree_path: &Path,
) -> anyhow::Result<()> {
    let expand_ctx = PathExpandContext::from_env()?;
    copy_or_migrate_session_for_continuation_with_context(
        config,
        parent,
        new_session_path,
        new_worktree_path,
        &expand_ctx,
    )
}

fn canonicalize_or_parent(path: &Path) -> Option<PathBuf> {
    if let Ok(canon) = path.canonicalize() {
        return Some(canon);
    }
    let parent = path.parent()?;
    let canon_parent = parent.canonicalize().ok()?;
    let file_name = path.file_name()?;
    Some(canon_parent.join(file_name))
}

fn push_unique_replacement(
    out: &mut Vec<(String, String)>,
    old_path: impl Into<String>,
    new_path: impl Into<String>,
) {
    let old_s = old_path.into();
    let new_s = new_path.into();
    if old_s.is_empty() || new_s.is_empty() || old_s == new_s {
        return;
    }
    if !out.iter().any(|(existing, _)| existing == &old_s) {
        out.push((old_s, new_s));
    }
}

fn infer_main_repo_root_from_session_path(session_path: &Path) -> Option<PathBuf> {
    let git_dir = session_path.parent()?.parent()?.parent()?;
    if git_dir.file_name().and_then(|n| n.to_str()) == Some(".git") {
        git_dir.parent().map(Path::to_path_buf)
    } else {
        None
    }
}

fn is_subpath_of_existing(replacements: &[(String, String)], candidate: &str) -> bool {
    replacements.iter().any(|(existing, _)| {
        candidate.starts_with(existing.as_str())
            && candidate.as_bytes().get(existing.len()) == Some(&b'/')
    })
}

fn build_worktree_path_replacements(
    parent: &RunReceipt,
    new_worktree_path: &Path,
    source_raw: Option<&str>,
) -> Vec<(String, String)> {
    let new_cep_name = new_worktree_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    let mut prior_ceps: Vec<&str> = Vec::new();
    for cep in std::iter::once(parent.cep.trim()).chain(parent.turns.iter().map(|t| t.cep.trim())) {
        if !cep.is_empty() && cep != new_cep_name && !prior_ceps.contains(&cep) {
            prior_ceps.push(cep);
        }
    }
    if prior_ceps.is_empty() && !parent.cep.trim().is_empty() {
        return Vec::new();
    }

    let new_raw = new_worktree_path.to_string_lossy().into_owned();
    let new_canon = canonicalize_or_parent(new_worktree_path)
        .map(|p| p.to_string_lossy().into_owned())
        .filter(|c| c != &new_raw);
    let inferred_main_root = infer_main_repo_root_from_session_path(&parent.session_path);

    let mut replacements = Vec::new();

    for prior_cep in &prior_ceps {
        if *prior_cep == "main" {
            if let Some(ref main_root) = inferred_main_root {
                if main_root == new_worktree_path {
                    continue;
                }
                let old_raw = main_root.to_string_lossy().into_owned();
                if let (Some(old_canon), Some(nc)) = (
                    canonicalize_or_parent(main_root).map(|p| p.to_string_lossy().into_owned()),
                    new_canon.as_deref(),
                ) {
                    push_unique_replacement(&mut replacements, old_canon, nc);
                }
                push_unique_replacement(&mut replacements, old_raw, new_raw.clone());
            }
        } else if let Some(parent_dir) = new_worktree_path.parent() {
            let old_sibling = parent_dir.join(prior_cep);
            if old_sibling != new_worktree_path {
                let old_raw = old_sibling.to_string_lossy().into_owned();
                if let (Some(old_canon), Some(nc)) = (
                    canonicalize_or_parent(&old_sibling).map(|p| p.to_string_lossy().into_owned()),
                    new_canon.as_deref(),
                ) {
                    push_unique_replacement(&mut replacements, old_canon, nc);
                }
                push_unique_replacement(&mut replacements, old_raw, new_raw.clone());
            }
        }
    }

    if let Some(raw) = source_raw {
        let had_main_cep = prior_ceps.contains(&"main");
        for line in raw.lines() {
            let trimmed = line.trim();
            if !trimmed.starts_with('{') {
                continue;
            }
            let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            let Some(cwd) = val
                .get("cwd")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            if cwd == new_raw
                || new_canon.as_deref() == Some(cwd)
                || is_subpath_of_existing(&replacements, cwd)
            {
                continue;
            }
            let cwd_path = Path::new(cwd);
            let cwd_name = cwd_path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if had_main_cep && !prior_ceps.contains(&cwd_name) {
                let is_main_checkout = cwd_path.join(".git").exists()
                    || inferred_main_root.as_deref() == Some(cwd_path)
                    || replacements.is_empty();
                if !is_main_checkout {
                    continue;
                }
            } else if !prior_ceps.is_empty() && !prior_ceps.contains(&cwd_name) {
                continue;
            }
            let target_new = match new_canon.as_ref() {
                Some(nc) if cwd.starts_with("/private/") && nc.starts_with("/private/") => {
                    nc.clone()
                }
                _ => new_raw.clone(),
            };
            push_unique_replacement(&mut replacements, cwd.to_string(), target_new);
        }
    }

    replacements.sort_by_key(|(a, _)| std::cmp::Reverse(a.len()));
    replacements
}

fn is_path_boundary_before(content: &str, idx: usize) -> bool {
    if idx == 0 {
        return true;
    }
    match content[..idx].chars().next_back() {
        None => true,
        Some(c) => !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-' | '.' | '/'),
    }
}

fn is_path_boundary_after(rest: &str) -> bool {
    match rest.chars().next() {
        None => true,
        Some(c) => !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-' | '.'),
    }
}

fn rewrite_worktree_paths(content: &str, replacements: &[(String, String)]) -> String {
    if replacements.is_empty()
        || !replacements
            .iter()
            .any(|(old, _)| content.contains(old.as_str()))
    {
        return content.to_string();
    }

    let mut out = String::with_capacity(content.len());
    let mut i = 0;
    while i < content.len() {
        let rest = &content[i..];
        let mut matched = None;
        if is_path_boundary_before(content, i) {
            for (old, new) in replacements {
                if rest.starts_with(old.as_str()) && is_path_boundary_after(&rest[old.len()..]) {
                    if new.starts_with(old.as_str())
                        && rest.starts_with(new.as_str())
                        && is_path_boundary_after(&rest[new.len()..])
                    {
                        matched = Some((new.len(), new.as_str()));
                    } else {
                        matched = Some((old.len(), new.as_str()));
                    }
                    break;
                }
            }
        }
        if let Some((advance, replacement)) = matched {
            out.push_str(replacement);
            i += advance;
        } else {
            let ch = rest.chars().next().expect("non-empty slice");
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn copy_or_rewrite_file(
    source_path: &Path,
    target_path: &Path,
    replacements: &[(String, String)],
) -> anyhow::Result<()> {
    if let Some(parent_dir) = target_path.parent() {
        fs::create_dir_all(parent_dir)?;
    }
    let is_jsonl = source_path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("jsonl"));

    if is_jsonl && !replacements.is_empty() {
        if let Ok(raw) = fs::read_to_string(source_path) {
            let rewritten = rewrite_worktree_paths(&raw, replacements);
            if source_path != target_path || rewritten != raw {
                cli_core::config::atomic_write_file(target_path, rewritten.as_bytes())?;
            }
            return Ok(());
        }
    }

    if source_path != target_path {
        fs::copy(source_path, target_path)?;
    }
    Ok(())
}

fn copy_companion_dir_recursive(
    src_dir: &Path,
    dst_dir: &Path,
    replacements: &[(String, String)],
) -> anyhow::Result<()> {
    if !src_dir.is_dir() || (src_dir == dst_dir && replacements.is_empty()) {
        return Ok(());
    }
    fs::create_dir_all(dst_dir)?;
    for entry in fs::read_dir(src_dir)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            continue;
        }
        let src_path = entry.path();
        let dst_path = dst_dir.join(entry.file_name());
        if file_type.is_dir() {
            copy_companion_dir_recursive(&src_path, &dst_path, replacements)?;
        } else if file_type.is_file() {
            copy_or_rewrite_file(&src_path, &dst_path, replacements)?;
        }
    }
    Ok(())
}

pub fn copy_or_migrate_session_for_continuation_with_context(
    config: &EffectiveConfig,
    parent: &RunReceipt,
    new_session_path: &Path,
    new_worktree_path: &Path,
    expand_ctx: &PathExpandContext,
) -> anyhow::Result<()> {
    let Some(source_path) = resolve_session_jsonl_path_with_context(config, parent, expand_ctx)
    else {
        return Ok(());
    };
    if !source_path.is_file() {
        return Ok(());
    }

    let source_raw = fs::read_to_string(&source_path).ok();
    let replacements =
        build_worktree_path_replacements(parent, new_worktree_path, source_raw.as_deref());
    let rewritten_source = source_raw
        .as_deref()
        .map(|raw| rewrite_worktree_paths(raw, &replacements));

    if let Some(ref rewritten) = rewritten_source {
        if source_path != new_session_path || Some(rewritten.as_str()) != source_raw.as_deref() {
            if let Some(parent_dir) = new_session_path.parent() {
                fs::create_dir_all(parent_dir)?;
            }
            cli_core::config::atomic_write_file(new_session_path, rewritten.as_bytes())?;
        }
    } else if source_path != new_session_path {
        if let Some(parent_dir) = new_session_path.parent() {
            fs::create_dir_all(parent_dir)?;
        }
        fs::copy(&source_path, new_session_path)?;
    }

    if let (Some(src_parent), Some(src_stem), Some(dst_parent), Some(dst_stem)) = (
        source_path.parent(),
        source_path.file_stem().and_then(|s| s.to_str()),
        new_session_path.parent(),
        new_session_path.file_stem().and_then(|s| s.to_str()),
    ) {
        if src_stem.ends_with(".session") && dst_stem.ends_with(".session") {
            let src_companion = src_parent.join(src_stem);
            let dst_companion = dst_parent.join(dst_stem);
            if src_companion.is_dir() {
                copy_companion_dir_recursive(&src_companion, &dst_companion, &replacements)?;
            }
        }
    }

    let session_file_pattern = config
        .profiles
        .get(&parent.profile)
        .and_then(|p| p.session_file.as_deref())
        .map(str::trim)
        .unwrap_or_default();

    let is_claude_projects =
        parent.profile == "claude" || session_file_pattern.contains("/projects/*/");
    if !is_claude_projects || !is_safe_session_id(&parent.session_id) {
        return Ok(());
    }

    let projects_base = if let Some((prefix, _)) = session_file_pattern.split_once("/*/") {
        expand_ctx.expand_path(prefix)
    } else {
        expand_ctx.expand_path("${CLAUDE_CONFIG_DIR:-~/.claude}/projects")
    };

    let session_id = parent.session_id.trim();
    let session_filename = format!("{}.jsonl", session_id);
    let companion_source_dir = source_path
        .parent()
        .map(|p| p.join(session_id))
        .filter(|d| d.is_dir())
        .or_else(|| {
            let pat = if session_file_pattern.contains("/projects/*/") {
                session_file_pattern.to_string()
            } else {
                format!(
                    "{}/{{session_id}}.jsonl",
                    projects_base.join("*").to_string_lossy()
                )
            };
            resolve_session_pattern(&pat, parent, expand_ctx)
                .and_then(|ext| ext.parent().map(|p| p.join(session_id)))
                .filter(|d| d.is_dir())
        });

    let mut slugs = Vec::new();
    if let Ok(canon_path) = new_worktree_path.canonicalize() {
        if canon_path != new_worktree_path {
            let canon_slug = encode_claude_project_slug(&canon_path);
            if !canon_slug.is_empty() {
                slugs.push(canon_slug);
            }
        }
    }
    let raw_slug = encode_claude_project_slug(new_worktree_path);
    if !raw_slug.is_empty() && !slugs.contains(&raw_slug) {
        slugs.push(raw_slug);
    }

    for slug in slugs {
        let target_dir = projects_base.join(&slug);
        let target_path = target_dir.join(&session_filename);
        if let Some(ref rewritten) = rewritten_source {
            if source_path != target_path || Some(rewritten.as_str()) != source_raw.as_deref() {
                fs::create_dir_all(&target_dir)?;
                cli_core::config::atomic_write_file(&target_path, rewritten.as_bytes())?;
            }
        } else if source_path != target_path {
            fs::create_dir_all(&target_dir)?;
            fs::copy(&source_path, &target_path)?;
        }

        if let Some(ref src_companion_dir) = companion_source_dir {
            let dst_companion_dir = target_dir.join(session_id);
            copy_companion_dir_recursive(src_companion_dir, &dst_companion_dir, &replacements)?;
        }
    }

    Ok(())
}

pub fn resolve_session_pattern(
    pattern: &str,
    receipt: &RunReceipt,
    expand_ctx: &PathExpandContext,
) -> Option<PathBuf> {
    let trimmed_pattern = pattern.trim();
    if trimmed_pattern.is_empty() {
        return None;
    }

    if trimmed_pattern.contains("{session_id}") && !is_safe_session_id(&receipt.session_id) {
        return None;
    }

    let substituted = trimmed_pattern
        .replace("{session_path}", &receipt.session_path.to_string_lossy())
        .replace("{session_id}", receipt.session_id.trim())
        .replace("{run_id}", receipt.run_id.trim());
    let expanded = expand_ctx.expand_str(&substituted);

    // Reject recursive `**` globs.
    if expanded.contains("**") {
        return None;
    }

    if !expanded.contains('*') {
        let candidate = PathBuf::from(&expanded);
        return candidate.is_file().then_some(candidate);
    }

    let preferred_cep = receipt.cep.trim();
    resolve_single_segment_glob(
        Path::new(&expanded),
        (!preferred_cep.is_empty()).then_some(preferred_cep),
    )
}

fn resolve_single_segment_glob(path: &Path, preferred_cep: Option<&str>) -> Option<PathBuf> {
    let components: Vec<Component<'_>> = path.components().collect();
    let mut wildcard_idx = None;
    let mut wildcard_pattern = String::new();

    for (idx, comp) in components.iter().enumerate() {
        let s = comp.as_os_str().to_str()?;
        if s.contains('*') {
            if wildcard_idx.is_some() {
                // Only single-segment `*` globs are permitted.
                return None;
            }
            if !matches!(comp, Component::Normal(_)) {
                return None;
            }
            wildcard_idx = Some(idx);
            wildcard_pattern = s.to_string();
        }
    }

    let idx = wildcard_idx?;
    let mut parent_dir = PathBuf::new();
    for comp in &components[..idx] {
        parent_dir.push(comp.as_os_str());
    }
    if parent_dir.as_os_str().is_empty() {
        parent_dir.push(".");
    }

    let mut suffix_rel = PathBuf::new();
    for comp in &components[idx + 1..] {
        suffix_rel.push(comp.as_os_str());
    }

    let preferred_cep_slug = preferred_cep
        .map(|cep| encode_claude_project_slug(Path::new(cep)))
        .map(|slug| slug.trim_matches('-').to_string())
        .filter(|slug| !slug.is_empty());

    let mut entries: Vec<_> = fs::read_dir(&parent_dir).ok()?.flatten().collect();
    entries.sort_by_key(|e| e.file_name());

    type SessionGlobRank = (u64, bool, bool, Option<std::time::SystemTime>);
    let mut best_match: Option<(SessionGlobRank, PathBuf)> = None;

    for entry in entries {
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        if !wildcard_segment_matches(&wildcard_pattern, name_str) {
            continue;
        }
        let entry_path = entry.path();
        let candidate = if suffix_rel.as_os_str().is_empty() {
            if !entry_path.is_file() {
                continue;
            }
            entry_path
        } else if entry_path.is_dir() {
            let joined = entry_path.join(&suffix_rel);
            if !joined.is_file() {
                continue;
            }
            joined
        } else {
            continue;
        };

        let meta = fs::metadata(&candidate).ok();
        let byte_len = meta.as_ref().map(|m| m.len()).unwrap_or(0);
        let mtime = meta.as_ref().and_then(|m| m.modified().ok());
        let cep_matches = preferred_cep_slug.as_deref().is_some_and(|cep_slug| {
            let trimmed_dir = name_str.trim_matches('-');
            trimmed_dir == cep_slug || trimmed_dir.ends_with(&format!("-{}", cep_slug))
        });
        let not_private_alias = !name_str.starts_with("-private-");
        let rank = (byte_len, cep_matches, not_private_alias, mtime);

        if best_match
            .as_ref()
            .is_none_or(|(best_rank, _)| rank > *best_rank)
        {
            best_match = Some((rank, candidate));
        }
    }

    best_match.map(|(_, path)| path)
}

fn wildcard_segment_matches(pattern: &str, text: &str) -> bool {
    if pattern == "*" {
        return !text.is_empty();
    }
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == text;
    }

    let mut remainder = text;
    if let Some(first) = parts.first() {
        if !first.is_empty() {
            let Some(rest) = remainder.strip_prefix(first) else {
                return false;
            };
            remainder = rest;
        }
    }
    if let Some(last) = parts.last() {
        if !last.is_empty() {
            let Some(rest) = remainder.strip_suffix(last) else {
                return false;
            };
            remainder = rest;
        }
    }
    for middle in &parts[1..parts.len() - 1] {
        if middle.is_empty() {
            continue;
        }
        let Some(pos) = remainder.find(middle) else {
            return false;
        };
        remainder = &remainder[pos + middle.len()..];
    }
    true
}

pub fn extract_session_id_from_jsonl(content: &str) -> Option<String> {
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let event_type = val.get("type").and_then(Value::as_str);
        let candidate = val
            .get("thread_id")
            .and_then(Value::as_str)
            .filter(|_| event_type.is_none() || event_type == Some("thread.started"))
            .or_else(|| val.get("sessionID").and_then(Value::as_str))
            .or_else(|| {
                val.get("part")
                    .and_then(|p| p.get("sessionID"))
                    .and_then(Value::as_str)
            });
        if let Some(id) = candidate {
            if is_safe_session_id(id) {
                return Some(id.trim().to_string());
            }
        }
    }
    None
}

fn is_valid_extracted_model(raw_model: &str) -> bool {
    let trimmed = raw_model.trim();
    !trimmed.is_empty()
        && !trimmed.eq_ignore_ascii_case("<synthetic>")
        && !trimmed.eq_ignore_ascii_case("synthetic")
        && !(trimmed.starts_with('<') && trimmed.ends_with('>'))
}

fn extract_model_from_jsonl_event(val: &Value) -> Option<&str> {
    let event_type = val.get("type").and_then(Value::as_str);
    if event_type == Some("model_change") {
        if let Some(m) = val
            .get("modelId")
            .or_else(|| val.get("model"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|m| is_valid_extracted_model(m))
        {
            return Some(m);
        }
    }

    if let Some(msg) = val.get("message") {
        let role = msg.get("role").and_then(Value::as_str).or(event_type);
        if role == Some("assistant") {
            if let Some(m) = msg
                .get("model")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|m| is_valid_extracted_model(m))
            {
                return Some(m);
            }
        }
    }

    let role = val.get("role").and_then(Value::as_str).or(event_type);
    if matches!(
        role,
        Some("assistant" | "turn.started" | "step_start" | "message")
    ) {
        if let Some(m) = val
            .get("model")
            .or_else(|| val.get("part").and_then(|p| p.get("model")))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|m| is_valid_extracted_model(m))
        {
            return Some(m);
        }
    }

    None
}

fn recorded_model_matches_extracted(recorded: &str, extracted: &str) -> bool {
    let (rec_base, _) = recorded.split_once(':').unwrap_or((recorded, ""));
    let (ext_base, _) = extracted.split_once(':').unwrap_or((extracted, ""));
    let rec_core = rec_base
        .rsplit_once('/')
        .map(|(_, b)| b)
        .unwrap_or(rec_base)
        .trim()
        .to_ascii_lowercase();
    let ext_core = ext_base
        .rsplit_once('/')
        .map(|(_, b)| b)
        .unwrap_or(ext_base)
        .trim()
        .to_ascii_lowercase();

    if rec_core.is_empty() || ext_core.is_empty() {
        return false;
    }
    if rec_core == ext_core {
        return true;
    }
    if let Some(rest) = ext_core.strip_prefix(&rec_core) {
        if let Some(tag) = rest.strip_prefix('-') {
            if tag == "latest" || (tag.len() >= 8 && tag.bytes().all(|b| b.is_ascii_digit())) {
                return true;
            }
        }
    }
    !rec_core.bytes().any(|b| b.is_ascii_digit())
        && ext_core.split(['-', '_']).any(|seg| seg == rec_core)
}

pub fn extract_last_session_model_from_jsonl(raw: &str, recorded: Option<&str>) -> Option<String> {
    let recorded_clean = recorded.map(str::trim).filter(|s| !s.is_empty());
    for line in raw.lines().rev() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if let Some(extracted) = extract_model_from_jsonl_event(&val) {
            if let Some(rec) = recorded_clean {
                if recorded_model_matches_extracted(rec, extracted) {
                    return Some(rec.to_string());
                }
            }
            return Some(extracted.to_string());
        }
    }
    recorded_clean.map(str::to_string)
}

pub fn resolve_effective_receipt_model(
    config: &EffectiveConfig,
    receipt: &RunReceipt,
) -> Option<String> {
    let recorded = receipt
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(session_path) = resolve_session_jsonl_path(config, receipt) {
        if let Ok(raw) = fs::read_to_string(&session_path) {
            return extract_last_session_model_from_jsonl(&raw, recorded);
        }
    }
    recorded.map(str::to_string)
}

const PRIORITY_ARG_KEYS: &[&str] = &[
    "command",
    "cmd",
    "path",
    "file_path",
    "filePath",
    "query",
    "pattern",
    "search",
    "url",
    "task",
    "prompt",
    "workflow",
    "tool",
    "server",
    "agent",
    "action",
    "id",
    "run_id",
    "session_id",
    "name",
    "title",
    "message",
];

const IGNORED_FALLBACK_KEYS: &[&str] = &[
    "content",
    "edits",
    "oldText",
    "newText",
    "old_string",
    "new_string",
    "patch",
    "diff",
    "timeout",
    "offset",
    "limit",
];

#[derive(Debug, Clone, PartialEq, Eq)]
enum SessionChunk {
    Boundary,
    ToolCall {
        formatted: String,
        tool_call_id: Option<String>,
    },
    AssistantText(String),
}

pub fn is_subagent_launch_line(line: &str) -> bool {
    line.trim_start().starts_with("[subagent:")
}

pub fn indent_formatted_session_lines(formatted: &str) -> String {
    let mut out = String::new();
    for line in formatted.lines() {
        if line.is_empty() {
            out.push('\n');
        } else {
            out.push_str("  ");
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

pub fn format_session_jsonl(content: &str) -> String {
    let mut out = String::new();
    let mut seen_codex_items = HashSet::new();
    for line in content.lines() {
        out.push_str(&format_session_jsonl_line_dedup(
            line,
            Some(&mut seen_codex_items),
        ));
    }
    out
}

pub fn format_session_jsonl_line(line: &str) -> String {
    format_session_jsonl_line_dedup(line, None)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompanionSubagentFile {
    pub path: PathBuf,
    pub rel_suffix: String,
    pub subagent_id: String,
    pub run_index: u32,
    pub first_timestamp: Option<String>,
}

fn is_non_symlink_dir(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| !m.file_type().is_symlink() && m.is_dir())
        .unwrap_or(false)
}

fn is_non_symlink_file(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| !m.file_type().is_symlink() && m.is_file())
        .unwrap_or(false)
}

fn read_first_event_timestamp(path: &Path) -> Option<String> {
    let file = File::open(path).ok()?;
    let reader = BufReader::new(file);
    for line in reader.lines().take(8).flatten() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if let Some(ts) = val
            .get("timestamp")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(ts.to_string());
        }
    }
    None
}

// Discover child subagent JSONL files in validated companion directories.
// Skip symlinks and unsafe path segments.
pub fn discover_companion_subagent_files(
    parent_session_path: &Path,
    session_id: &str,
) -> Vec<CompanionSubagentFile> {
    let Some(parent_dir) = parent_session_path.parent() else {
        return Vec::new();
    };
    let mut files = Vec::new();

    if let Some(stem_str) = parent_session_path.file_stem().and_then(|s| s.to_str()) {
        if let Some(run_prefix) = stem_str.strip_suffix(".session") {
            if is_safe_session_id(run_prefix) {
                let pi_companion_dir = parent_dir.join(stem_str);
                if is_non_symlink_dir(&pi_companion_dir) {
                    if let Ok(sub_entries) = fs::read_dir(&pi_companion_dir) {
                        for sub_entry in sub_entries.flatten() {
                            let Ok(sub_ft) = sub_entry.file_type() else {
                                continue;
                            };
                            if sub_ft.is_symlink() || !sub_ft.is_dir() {
                                continue;
                            }
                            let sub_name = sub_entry.file_name();
                            let Some(subagent_id) = sub_name.to_str() else {
                                continue;
                            };
                            if !is_safe_session_id(subagent_id) {
                                continue;
                            }
                            let Ok(run_entries) = fs::read_dir(sub_entry.path()) else {
                                continue;
                            };
                            for run_entry in run_entries.flatten() {
                                let Ok(run_ft) = run_entry.file_type() else {
                                    continue;
                                };
                                if run_ft.is_symlink() || !run_ft.is_dir() {
                                    continue;
                                }
                                let run_os = run_entry.file_name();
                                let Some(run_name) = run_os.to_str() else {
                                    continue;
                                };
                                if !run_name.starts_with("run-") || !is_safe_session_id(run_name) {
                                    continue;
                                }
                                let run_index = run_name
                                    .strip_prefix("run-")
                                    .and_then(|n| n.parse::<u32>().ok())
                                    .unwrap_or(u32::MAX);
                                let jsonl_path = run_entry.path().join("session.jsonl");
                                if !is_non_symlink_file(&jsonl_path) {
                                    continue;
                                }
                                let first_timestamp = read_first_event_timestamp(&jsonl_path);
                                files.push(CompanionSubagentFile {
                                    path: jsonl_path,
                                    rel_suffix: format!(
                                        "{}/{}/session.jsonl",
                                        subagent_id, run_name
                                    ),
                                    subagent_id: subagent_id.to_string(),
                                    run_index,
                                    first_timestamp,
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    let mut candidate_session_ids = Vec::new();
    let trimmed_sid = session_id.trim();
    if is_safe_session_id(trimmed_sid) {
        candidate_session_ids.push(trimmed_sid.to_string());
    }
    if let Some(stem_str) = parent_session_path.file_stem().and_then(|s| s.to_str()) {
        if !stem_str.ends_with(".session")
            && is_safe_session_id(stem_str)
            && !candidate_session_ids.iter().any(|s| s == stem_str)
        {
            candidate_session_ids.push(stem_str.to_string());
        }
    }

    for sid in candidate_session_ids {
        let claude_companion_dir = parent_dir.join(&sid);
        if !is_non_symlink_dir(&claude_companion_dir) {
            continue;
        }
        let subagents_dir = claude_companion_dir.join("subagents");
        if !is_non_symlink_dir(&subagents_dir) {
            continue;
        }
        let Ok(entries) = fs::read_dir(&subagents_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() || !ft.is_file() {
                continue;
            }
            let file_os = entry.file_name();
            let Some(file_name) = file_os.to_str() else {
                continue;
            };
            let Some(agent_stem) = file_name.strip_suffix(".jsonl") else {
                continue;
            };
            if !is_safe_session_id(agent_stem) {
                continue;
            }
            let jsonl_path = entry.path();
            if !is_non_symlink_file(&jsonl_path) {
                continue;
            }
            let first_timestamp = read_first_event_timestamp(&jsonl_path);
            files.push(CompanionSubagentFile {
                path: jsonl_path,
                rel_suffix: format!("subagents/{}", file_name),
                subagent_id: agent_stem.to_string(),
                run_index: 0,
                first_timestamp,
            });
        }
    }

    files.sort_by(|a, b| {
        let ts_cmp = match (&a.first_timestamp, &b.first_timestamp) {
            (Some(ta), Some(tb)) => ta.cmp(tb),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        };
        ts_cmp
            .then_with(|| a.run_index.cmp(&b.run_index))
            .then_with(|| a.rel_suffix.cmp(&b.rel_suffix))
    });
    files
}

#[derive(Debug, Default, Clone)]
pub struct CompanionFileCursor {
    pub offset: u64,
    pub line_buf: String,
    seen_codex_items: HashSet<String>,
}

impl CompanionFileCursor {
    fn read_and_drain(&mut self, path: &Path, complete_lines_only: bool) -> String {
        if let Ok(mut file) = File::open(path) {
            let len = file.metadata().map(|m| m.len()).unwrap_or(0);
            if len > self.offset && file.seek(SeekFrom::Start(self.offset)).is_ok() {
                let mut buf = Vec::new();
                if file.read_to_end(&mut buf).is_ok() && !buf.is_empty() {
                    self.offset += buf.len() as u64;
                    self.line_buf.push_str(&String::from_utf8_lossy(&buf));
                }
            }
        }
        let raw_chunk = if complete_lines_only {
            let Some(last_newline) = self.line_buf.rfind('\n') else {
                return String::new();
            };
            self.line_buf.drain(..=last_newline).collect::<String>()
        } else {
            if self.line_buf.is_empty() {
                return String::new();
            }
            std::mem::take(&mut self.line_buf)
        };
        let mut formatted = String::new();
        for line in raw_chunk.lines() {
            formatted.push_str(&format_session_jsonl_line_dedup(
                line,
                Some(&mut self.seen_codex_items),
            ));
        }
        indent_formatted_session_lines(&formatted)
    }
}

#[derive(Debug, Default, Clone)]
pub struct CompanionStreamState {
    pub cursors: BTreeMap<PathBuf, CompanionFileCursor>,
    pub parent_seen_codex_items: HashSet<String>,
    pub has_launched_subagent: bool,
}

impl CompanionStreamState {
    pub fn drain_companion_updates(
        &mut self,
        parent_session_path: &Path,
        session_id: &str,
        complete_lines_only: bool,
    ) -> String {
        if !self.has_launched_subagent {
            return String::new();
        }
        let companions = discover_companion_subagent_files(parent_session_path, session_id);
        let mut out = String::new();
        for comp in companions {
            let cursor = self.cursors.entry(comp.path.clone()).or_default();
            out.push_str(&cursor.read_and_drain(&comp.path, complete_lines_only));
        }
        out
    }

    pub fn format_parent_chunk_with_companions(
        &mut self,
        parent_chunk: &str,
        parent_session_path: &Path,
        session_id: &str,
        complete_lines_only: bool,
    ) -> String {
        let mut out = String::new();
        if self.has_launched_subagent {
            out.push_str(&self.drain_companion_updates(
                parent_session_path,
                session_id,
                complete_lines_only,
            ));
        }
        for line in parent_chunk.lines() {
            let formatted =
                format_session_jsonl_line_dedup(line, Some(&mut self.parent_seen_codex_items));
            for fline in formatted.lines() {
                out.push_str(fline);
                out.push('\n');
                if is_subagent_launch_line(fline) {
                    self.has_launched_subagent = true;
                    out.push_str(&self.drain_companion_updates(
                        parent_session_path,
                        session_id,
                        complete_lines_only,
                    ));
                }
            }
        }
        out
    }
}

enum ParentRenderItem {
    Line(String),
    SubagentLaunch {
        slot_idx: usize,
        header_line: String,
    },
}

struct SubagentLaunchSlot {
    tool_call_id: Option<String>,
    assigned_companions: Vec<usize>,
}

struct SubagentResultRef {
    tool_call_id: Option<String>,
    raw_text: String,
    preceding_slot_count: usize,
}

fn contains_companion_rel_suffix(haystack: &str, rel_suffix: &str) -> bool {
    let normalized;
    let text = if haystack.contains("\\/") {
        normalized = haystack.replace("\\/", "/");
        normalized.as_str()
    } else {
        haystack
    };
    let mut start = 0;
    while let Some(pos) = text[start..].find(rel_suffix) {
        let abs_pos = start + pos;
        let boundary_before = match text[..abs_pos].chars().next_back() {
            None => true,
            Some(c) => !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-'),
        };
        let after_idx = abs_pos + rel_suffix.len();
        let boundary_after = match text[after_idx..].chars().next() {
            None => true,
            Some(c) => !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-' | '.' | '/'),
        };
        if boundary_before && boundary_after {
            return true;
        }
        start = abs_pos + 1;
    }
    false
}

fn contains_companion_subagent_id(haystack: &str, subagent_id: &str) -> bool {
    if subagent_id.is_empty() {
        return false;
    }
    let mut start = 0;
    while let Some(pos) = haystack[start..].find(subagent_id) {
        let abs_pos = start + pos;
        let boundary_before = match haystack[..abs_pos].chars().next_back() {
            None => true,
            Some(c) => !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-'),
        };
        let after_idx = abs_pos + subagent_id.len();
        let boundary_after = match haystack[after_idx..].chars().next() {
            None => true,
            Some(c) => !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-'),
        };
        if boundary_before && boundary_after {
            return true;
        }
        start = abs_pos + 1;
    }
    false
}

fn collect_subagent_result_refs(
    val: &Value,
    raw_line: &str,
    preceding_slot_count: usize,
    out: &mut Vec<SubagentResultRef>,
) {
    if preceding_slot_count == 0 {
        return;
    }
    let event_type = val.get("type").and_then(Value::as_str);
    if matches!(event_type, Some("custom_message" | "custom")) {
        out.push(SubagentResultRef {
            tool_call_id: extract_tool_call_id(val),
            raw_text: raw_line.to_string(),
            preceding_slot_count,
        });
        return;
    }
    if matches!(
        event_type,
        Some("toolResult" | "tool_result" | "function_call_output")
    ) {
        let id = val
            .get("part")
            .and_then(extract_tool_call_id)
            .or_else(|| extract_tool_call_id(val));
        out.push(SubagentResultRef {
            tool_call_id: id,
            raw_text: raw_line.to_string(),
            preceding_slot_count,
        });
        return;
    }

    let msg = val.get("message").unwrap_or(val);
    let role = msg.get("role").and_then(Value::as_str).or(event_type);
    if matches!(role, Some("toolResult" | "tool" | "tool_result")) {
        let id = extract_tool_call_id(msg).or_else(|| extract_tool_call_id(val));
        out.push(SubagentResultRef {
            tool_call_id: id,
            raw_text: raw_line.to_string(),
            preceding_slot_count,
        });
        return;
    }

    if role == Some("user") {
        if let Some(Value::Array(items)) = msg.get("content") {
            for item in items {
                if matches!(
                    item.get("type").and_then(Value::as_str),
                    Some("tool_result" | "toolResult")
                ) {
                    out.push(SubagentResultRef {
                        tool_call_id: extract_tool_call_id(item),
                        raw_text: item.to_string(),
                        preceding_slot_count,
                    });
                }
            }
        }
    }
}

pub fn format_session_jsonl_with_companion(
    parent_raw: &str,
    parent_session_path: &Path,
    session_id: &str,
) -> String {
    let mut state = CompanionStreamState::default();
    format_session_jsonl_with_companion_state(
        parent_raw,
        parent_session_path,
        session_id,
        false,
        &mut state,
    )
}

// Match referenced run IDs and relative suffixes against the discovered companion allowlist only.
// Never open a raw path string from the parent transcript directly.
pub fn format_session_jsonl_with_companion_state(
    parent_raw: &str,
    parent_session_path: &Path,
    session_id: &str,
    complete_lines_only: bool,
    state: &mut CompanionStreamState,
) -> String {
    let mut items = Vec::new();
    let mut launch_slots: Vec<SubagentLaunchSlot> = Vec::new();
    let mut result_refs = Vec::new();

    for line in parent_raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let mut chunks = Vec::new();
        collect_session_event_chunks(&val, Some(&mut state.parent_seen_codex_items), &mut chunks);
        for chunk in chunks {
            match chunk {
                SessionChunk::ToolCall {
                    formatted,
                    tool_call_id,
                } => {
                    if is_subagent_launch_line(&formatted) {
                        let slot_idx = launch_slots.len();
                        launch_slots.push(SubagentLaunchSlot {
                            tool_call_id,
                            assigned_companions: Vec::new(),
                        });
                        items.push(ParentRenderItem::SubagentLaunch {
                            slot_idx,
                            header_line: formatted,
                        });
                    } else {
                        items.push(ParentRenderItem::Line(formatted));
                    }
                }
                SessionChunk::AssistantText(text) => {
                    items.push(ParentRenderItem::Line(text));
                }
                SessionChunk::Boundary => {}
            }
        }
        collect_subagent_result_refs(&val, trimmed, launch_slots.len(), &mut result_refs);
    }

    if launch_slots.is_empty() {
        let mut out = String::new();
        for item in items {
            if let ParentRenderItem::Line(line) = item {
                out.push_str(&line);
                out.push('\n');
            }
        }
        return out;
    }

    state.has_launched_subagent = true;
    let companions = discover_companion_subagent_files(parent_session_path, session_id);
    let mut assigned = vec![false; companions.len()];

    for rref in &result_refs {
        let mut matched_indices: Vec<usize> = (0..companions.len())
            .filter(|&idx| {
                !assigned[idx]
                    && contains_companion_rel_suffix(&rref.raw_text, &companions[idx].rel_suffix)
            })
            .collect();
        if matched_indices.is_empty() {
            matched_indices = (0..companions.len())
                .filter(|&idx| {
                    !assigned[idx]
                        && contains_companion_subagent_id(
                            &rref.raw_text,
                            &companions[idx].subagent_id,
                        )
                })
                .collect();
        }
        if matched_indices.is_empty() {
            continue;
        }

        let target_slot_idx = rref
            .tool_call_id
            .as_deref()
            .and_then(|tc_id| {
                launch_slots[..rref.preceding_slot_count]
                    .iter()
                    .position(|s| s.tool_call_id.as_deref() == Some(tc_id))
            })
            .or_else(|| {
                launch_slots[..rref.preceding_slot_count]
                    .iter()
                    .position(|s| s.assigned_companions.is_empty())
            })
            .unwrap_or_else(|| rref.preceding_slot_count.saturating_sub(1));

        for comp_idx in matched_indices {
            assigned[comp_idx] = true;
            launch_slots[target_slot_idx]
                .assigned_companions
                .push(comp_idx);
        }
    }

    for (comp_idx, is_assigned) in assigned.iter_mut().enumerate() {
        if *is_assigned {
            continue;
        }
        let target_slot_idx = launch_slots
            .iter()
            .position(|s| s.assigned_companions.is_empty())
            .or_else(|| {
                launch_slots.iter().position(|s| {
                    s.assigned_companions.iter().any(|&existing| {
                        companions[existing].subagent_id == companions[comp_idx].subagent_id
                    })
                })
            })
            .unwrap_or_else(|| launch_slots.len() - 1);
        *is_assigned = true;
        launch_slots[target_slot_idx]
            .assigned_companions
            .push(comp_idx);
    }

    let mut out = String::new();
    for item in items {
        match item {
            ParentRenderItem::Line(line) => {
                out.push_str(&line);
                out.push('\n');
            }
            ParentRenderItem::SubagentLaunch {
                slot_idx,
                header_line,
            } => {
                out.push_str(&header_line);
                out.push('\n');
                for &comp_idx in &launch_slots[slot_idx].assigned_companions {
                    let comp_path = &companions[comp_idx].path;
                    let cursor = state.cursors.entry(comp_path.clone()).or_default();
                    out.push_str(&cursor.read_and_drain(comp_path, complete_lines_only));
                }
            }
        }
    }
    out
}

fn collect_session_jsonl_chunks(content: &str) -> Vec<SessionChunk> {
    let mut chunks = Vec::new();
    let mut seen_codex_items = HashSet::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        collect_session_event_chunks(&val, Some(&mut seen_codex_items), &mut chunks);
    }
    chunks
}

fn extract_trailing_assistant_summary_from_chunks(chunks: &[SessionChunk]) -> Option<String> {
    let last_non_text_idx = chunks
        .iter()
        .rposition(|c| matches!(c, SessionChunk::Boundary | SessionChunk::ToolCall { .. }));
    let trailing_slice = match last_non_text_idx {
        Some(idx) => &chunks[idx + 1..],
        None => chunks,
    };

    let trailing_texts: Vec<&str> = trailing_slice
        .iter()
        .filter_map(|c| match c {
            SessionChunk::AssistantText(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();

    if trailing_texts.is_empty() {
        return None;
    }

    let joined = trailing_texts.join("\n");
    let trimmed = joined.trim();
    (!trimmed.is_empty()).then(|| crate::commands::exec::truncate_summary(trimmed))
}

pub fn extract_trailing_assistant_summary_from_session_jsonl(content: &str) -> Option<String> {
    let chunks = collect_session_jsonl_chunks(content);
    extract_trailing_assistant_summary_from_chunks(&chunks)
}

pub fn extract_summary_from_session_jsonl(content: &str) -> Option<String> {
    let chunks = collect_session_jsonl_chunks(content);
    if let Some(summary) = extract_trailing_assistant_summary_from_chunks(&chunks) {
        return Some(summary);
    }

    chunks.iter().rev().find_map(|c| match c {
        SessionChunk::AssistantText(text)
        | SessionChunk::ToolCall {
            formatted: text, ..
        } => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| crate::commands::exec::truncate_summary(trimmed))
        }
        SessionChunk::Boundary => None,
    })
}

fn format_session_jsonl_line_dedup(
    line: &str,
    seen_codex_items: Option<&mut HashSet<String>>,
) -> String {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
        return String::new();
    };
    format_session_event_value(&val, seen_codex_items)
}

fn format_session_event_value(
    val: &Value,
    seen_codex_items: Option<&mut HashSet<String>>,
) -> String {
    let mut chunks = Vec::new();
    collect_session_event_chunks(val, seen_codex_items, &mut chunks);
    let mut out = String::new();
    for chunk in chunks {
        match chunk {
            SessionChunk::ToolCall {
                formatted: line, ..
            }
            | SessionChunk::AssistantText(line) => {
                out.push_str(&line);
                out.push('\n');
            }
            SessionChunk::Boundary => {}
        }
    }
    out
}

fn collect_session_event_chunks(
    val: &Value,
    seen_codex_items: Option<&mut HashSet<String>>,
    out: &mut Vec<SessionChunk>,
) {
    let event_type = val.get("type").and_then(Value::as_str);

    if matches!(event_type, Some("turn.started" | "step_start")) {
        out.push(SessionChunk::Boundary);
        return;
    }

    // Codex JSONL events: `{"type":"item.completed"|"item.started","item":{...}}`
    if matches!(event_type, Some("item.completed" | "item.started")) {
        if let Some(item) = val.get("item") {
            if let Some(chunk) = parse_codex_item_chunk(item) {
                if let Some(seen) = seen_codex_items {
                    if let Some(id) = item
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
                        let key = format!("{}:{}", item_type, id);
                        if !seen.insert(key) {
                            return;
                        }
                    }
                }
                out.push(chunk);
            }
        }
        return;
    }

    // OpenCode JSONL events with `part` or top-level `type == "text"`
    if let Some(part) = val.get("part") {
        let part_type = part.get("type").and_then(Value::as_str);
        if event_type == Some("text") || part_type == Some("text") {
            if let Some(text) = part
                .get("text")
                .or_else(|| val.get("text"))
                .and_then(Value::as_str)
            {
                push_assistant_text_chunk(out, text);
            }
            return;
        }
        if matches!(
            event_type,
            Some("tool_use" | "tool" | "toolCall" | "tool_call" | "function_call")
        ) || matches!(
            part_type,
            Some("tool" | "tool_use" | "toolCall" | "tool_call" | "function_call")
        ) {
            if let Some(formatted) =
                format_tool_call_block(part).or_else(|| format_tool_call_block(val))
            {
                out.push(SessionChunk::ToolCall {
                    formatted,
                    tool_call_id: extract_tool_call_id(part).or_else(|| extract_tool_call_id(val)),
                });
            }
            return;
        }
    } else if event_type == Some("text") && val.get("message").is_none() {
        if let Some(text) = val.get("text").and_then(Value::as_str) {
            push_assistant_text_chunk(out, text);
        }
        return;
    }

    if matches!(
        event_type,
        Some("toolCall" | "tool_use" | "tool" | "tool_call" | "function_call")
    ) {
        if let Some(formatted) = format_tool_call_block(val) {
            out.push(SessionChunk::ToolCall {
                formatted,
                tool_call_id: extract_tool_call_id(val),
            });
        }
        return;
    }

    let msg = val.get("message").unwrap_or(val);
    let role = msg.get("role").and_then(Value::as_str).or(event_type);
    if role == Some("user") {
        out.push(SessionChunk::Boundary);
        return;
    }
    if role != Some("assistant") {
        return;
    }

    match msg.get("content") {
        Some(Value::String(text)) => {
            push_assistant_text_chunk(out, text);
        }
        Some(Value::Array(items)) => {
            for item in items {
                match item.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(text) = item.get("text").and_then(Value::as_str) {
                            push_assistant_text_chunk(out, text);
                        }
                    }
                    Some("toolCall" | "tool_use" | "tool" | "tool_call" | "function_call") => {
                        if let Some(formatted) = format_tool_call_block(item) {
                            out.push(SessionChunk::ToolCall {
                                formatted,
                                tool_call_id: extract_tool_call_id(item),
                            });
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }

    if let Some(tool_calls) = msg.get("tool_calls").and_then(Value::as_array) {
        for tc in tool_calls {
            let target = tc.get("function").unwrap_or(tc);
            if let Some(formatted) = format_tool_call_block(target) {
                out.push(SessionChunk::ToolCall {
                    formatted,
                    tool_call_id: extract_tool_call_id(tc).or_else(|| extract_tool_call_id(target)),
                });
            }
        }
    }
}

fn parse_codex_item_chunk(item: &Value) -> Option<SessionChunk> {
    match item.get("type").and_then(Value::as_str) {
        Some("agent_message") => {
            let text = item.get("text").and_then(Value::as_str)?;
            let cleaned = clean_assistant_text(text)?;
            Some(SessionChunk::AssistantText(cleaned))
        }
        Some("command_execution") => {
            let cmd_summary = match item.get("command") {
                Some(Value::String(s)) => summarize_arg_str(s),
                Some(Value::Array(arr)) => {
                    let joined = arr
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(" ");
                    summarize_arg_str(&joined)
                }
                _ => None,
            };
            let line = match cmd_summary {
                Some(cmd) if !cmd.is_empty() => format!("[bash] {}", cmd),
                _ => "[bash]".to_string(),
            };
            Some(SessionChunk::ToolCall {
                formatted: line,
                tool_call_id: extract_tool_call_id(item),
            })
        }
        Some("mcp_tool_call" | "tool_call" | "tool_use" | "function_call") => {
            format_tool_call_block(item).map(|formatted| SessionChunk::ToolCall {
                formatted,
                tool_call_id: extract_tool_call_id(item),
            })
        }
        _ => None,
    }
}

fn clean_assistant_text(text: &str) -> Option<String> {
    let cleaned = text.trim_matches('\n').trim_end();
    (!cleaned.trim().is_empty()).then(|| cleaned.to_string())
}

fn push_assistant_text_chunk(out: &mut Vec<SessionChunk>, text: &str) {
    if let Some(cleaned) = clean_assistant_text(text) {
        out.push(SessionChunk::AssistantText(cleaned));
    }
}

fn format_subagent_tool_call(name: &str, args_val: Option<&Value>) -> Option<String> {
    let is_subagent_tool = name.eq_ignore_ascii_case("subagent");
    let is_claude_task_tool = matches!(name, "Task" | "Agent" | "task" | "agent");
    if !is_subagent_tool && !is_claude_task_tool {
        return None;
    }

    let parsed_str;
    let map = match args_val {
        Some(Value::Object(m)) => Some(m),
        Some(Value::String(s)) => {
            parsed_str = serde_json::from_str::<Value>(s).ok();
            parsed_str.as_ref().and_then(Value::as_object)
        }
        _ => None,
    };

    let Some(map) = map else {
        return is_subagent_tool.then(|| "[subagent]".to_string());
    };

    let action = map
        .get("action")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let agent = map
        .get("agent")
        .or_else(|| map.get("subagent_type"))
        .or_else(|| map.get("subagent"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if is_subagent_tool {
        if let Some(act) = action {
            let is_launch_action =
                matches!(act.to_ascii_lowercase().as_str(), "run" | "start") && agent.is_some();
            if !is_launch_action {
                let target_id = ["id", "runId", "run_id", "sessionId", "session_id", "agent"]
                    .iter()
                    .find_map(|k| map.get(*k).and_then(value_to_arg_summary));
                return match target_id {
                    Some(id) if !id.is_empty() => Some(format!("[subagent] {} {}", act, id)),
                    _ => Some(format!("[subagent] {}", act)),
                };
            }
        }
    }

    let summary = ["label", "description", "title", "task", "prompt", "message"]
        .iter()
        .find_map(|k| map.get(*k).and_then(value_to_arg_summary));

    if let Some(agent_name) = agent {
        return match summary {
            Some(s) if !s.is_empty() => Some(format!("[subagent:{}] {}", agent_name, s)),
            _ => Some(format!("[subagent:{}]", agent_name)),
        };
    }

    if is_claude_task_tool {
        if let Some(s) = summary.filter(|s| !s.is_empty()) {
            return Some(format!("[subagent:{}] {}", name.to_ascii_lowercase(), s));
        }
    }

    None
}

fn format_tool_call_block(block: &Value) -> Option<String> {
    let name = block
        .get("name")
        .or_else(|| block.get("tool"))
        .and_then(Value::as_str)?
        .trim();
    if name.is_empty() {
        return None;
    }

    let args_val = block
        .get("arguments")
        .or_else(|| block.get("input"))
        .or_else(|| block.get("args"))
        .or_else(|| {
            block.get("state").and_then(|s| {
                s.get("input")
                    .or_else(|| s.get("arguments"))
                    .or_else(|| s.get("args"))
            })
        });

    if let Some(subagent_line) = format_subagent_tool_call(name, args_val) {
        return Some(subagent_line);
    }

    match extract_tool_key_arg(args_val) {
        Some(arg) if !arg.is_empty() => Some(format!("[{}] {}", name, arg)),
        _ => Some(format!("[{}]", name)),
    }
}

fn extract_tool_key_arg(args_val: Option<&Value>) -> Option<String> {
    let val = args_val?;
    match val {
        Value::String(s) => {
            if let Ok(parsed) = serde_json::from_str::<Value>(s) {
                if parsed.is_object() {
                    return extract_tool_key_arg(Some(&parsed));
                }
            }
            summarize_arg_str(s)
        }
        Value::Object(map) => {
            for key in PRIORITY_ARG_KEYS {
                if let Some(v) = map.get(*key) {
                    if let Some(s) = value_to_arg_summary(v) {
                        return Some(s);
                    }
                }
            }
            for (k, v) in map {
                if !IGNORED_FALLBACK_KEYS.contains(&k.as_str()) {
                    if let Some(s) = value_to_arg_summary(v) {
                        return Some(s);
                    }
                }
            }
            None
        }
        _ => None,
    }
}

fn value_to_arg_summary(val: &Value) -> Option<String> {
    match val {
        Value::String(s) => summarize_arg_str(s),
        _ => None,
    }
}

fn summarize_arg_str(s: &str) -> Option<String> {
    let joined = s
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if joined.is_empty() {
        return None;
    }
    const MAX_ARG_CHARS: usize = 200;
    let mut out: String = joined.chars().take(MAX_ARG_CHARS).collect();
    if joined.chars().count() > MAX_ARG_CHARS {
        out.push_str("...");
    }
    Some(out)
}

fn is_valid_github_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
}

pub fn parse_github_owner_repo(remote_url: &str) -> Option<(String, String)> {
    let trimmed = remote_url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }

    let path_part = if let Some((_, rest)) = trimmed.split_once("://") {
        let (authority, after_host) = rest.split_once('/')?;
        let host_port = authority
            .rsplit_once('@')
            .map(|(_, hp)| hp)
            .unwrap_or(authority);
        let host = host_port
            .split_once(':')
            .map(|(h, _)| h)
            .unwrap_or(host_port);
        if !host.eq_ignore_ascii_case("github.com") && !host.eq_ignore_ascii_case("www.github.com")
        {
            return None;
        }
        after_host
    } else if let Some((before_colon, after_colon)) = trimmed.split_once(':') {
        let host = before_colon
            .rsplit_once('@')
            .map(|(_, h)| h)
            .unwrap_or(before_colon);
        if !host.eq_ignore_ascii_case("github.com") && !host.eq_ignore_ascii_case("www.github.com")
        {
            return None;
        }
        after_colon
    } else {
        return None;
    };

    let cleaned = path_part.trim_matches('/');
    let mut parts = cleaned.split('/');
    let owner = parts.next()?;
    let raw_repo = parts.next()?;
    if parts.next().is_some() {
        return None;
    }

    let repo = raw_repo
        .strip_suffix(".git")
        .or_else(|| raw_repo.strip_suffix(".GIT"))
        .unwrap_or(raw_repo);

    if !is_valid_github_segment(owner) || !is_valid_github_segment(repo) {
        return None;
    }

    Some((owner.to_string(), repo.to_string()))
}

pub fn resolve_origin_github_repo(git: &git_core::GitRunner) -> Option<(String, String)> {
    let url = git.git(&["remote", "get-url", "origin"]).ok()?;
    parse_github_owner_repo(&url)
}

fn push_unique_pr_url(
    out: &mut Vec<String>,
    seen_lower: &mut HashSet<String>,
    url: String,
    origin_repo: Option<(&str, &str)>,
) {
    for candidate in extract_pr_urls_from_text(&url, origin_repo) {
        let key = candidate.to_ascii_lowercase();
        if seen_lower.insert(key) {
            out.push(candidate);
        }
    }
}

pub fn extract_pr_urls_from_text(text: &str, origin_repo: Option<(&str, &str)>) -> Vec<String> {
    let mut urls = Vec::new();
    let mut seen_lower = HashSet::new();
    extract_pr_urls_from_text_into(text, origin_repo, &mut urls, &mut seen_lower);
    urls
}

fn extract_pr_urls_from_text_into(
    text: &str,
    origin_repo: Option<(&str, &str)>,
    out: &mut Vec<String>,
    seen_lower: &mut HashSet<String>,
) {
    const PREFIXES: &[&str] = &["https://github.com/", "https://www.github.com/"];

    let mut search_start = 0;
    while search_start < text.len() {
        let slice = &text[search_start..];
        let mut next_match: Option<(usize, usize)> = None;
        for prefix in PREFIXES {
            if let Some(pos) = slice.find(prefix) {
                match next_match {
                    Some((best_pos, _)) if pos >= best_pos => {}
                    _ => next_match = Some((pos, prefix.len())),
                }
            }
        }

        let Some((rel_pos, prefix_len)) = next_match else {
            break;
        };

        let after_prefix_idx = search_start + rel_pos + prefix_len;
        search_start = after_prefix_idx;
        let rest = &text[after_prefix_idx..];

        let Some((owner, after_owner)) = rest.split_once('/') else {
            continue;
        };
        if !is_valid_github_segment(owner) {
            continue;
        }

        let Some((raw_repo, after_repo)) = after_owner.split_once('/') else {
            continue;
        };
        let repo = raw_repo.strip_suffix(".git").unwrap_or(raw_repo);
        if !is_valid_github_segment(repo) {
            continue;
        }

        let Some(after_pull) = after_repo
            .strip_prefix("pull/")
            .or_else(|| after_repo.strip_prefix("pulls/"))
        else {
            continue;
        };

        let digit_len = after_pull
            .bytes()
            .take_while(|b| b.is_ascii_digit())
            .count();
        if digit_len == 0 {
            continue;
        }

        let number = &after_pull[..digit_len];
        if !number.bytes().any(|b| b != b'0') {
            continue;
        }

        let remainder = &after_pull[digit_len..];
        if let Some(next_ch) = remainder.chars().next() {
            if next_ch.is_ascii_alphanumeric() || next_ch == '_' || next_ch == '-' {
                continue;
            }
        }

        if let Some((orig_owner, orig_repo)) = origin_repo {
            if !owner.eq_ignore_ascii_case(orig_owner) || !repo.eq_ignore_ascii_case(orig_repo) {
                continue;
            }
        }

        let canonical = format!("https://github.com/{}/{}/pull/{}", owner, repo, number);
        let key = canonical.to_ascii_lowercase();
        if seen_lower.insert(key) {
            out.push(canonical);
        }
    }
}

fn is_pr_command(cmd: &str) -> bool {
    for segment in cmd.split([';', '|', '&', '\n', '(', ')', '`']) {
        if is_pr_command_segment(segment) {
            return true;
        }
    }
    false
}

fn is_pr_command_segment(segment: &str) -> bool {
    let tokens: Vec<String> = segment
        .split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>'))
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase())
        .collect();

    for (idx, tok) in tokens.iter().enumerate() {
        let bin = tok.rsplit('/').next().unwrap_or(tok.as_str());
        if bin == "gh" && is_gh_current_branch_pr_args(&tokens[idx + 1..]) {
            return true;
        }
        if bin == "git" && tokens[idx + 1..].iter().any(|t| t == "push") {
            return true;
        }
        if bin == "hub" && tokens[idx + 1..].iter().any(|t| t == "pull-request") {
            return true;
        }
    }
    false
}

// Match `gh pr` commands that create a PR or inspect the checked-out branch PR.
// Exclude repo-wide queries (`list`, `status`) and commands with an explicit PR target (`gh pr view 47`).
fn is_gh_current_branch_pr_args(args: &[String]) -> bool {
    let mut idx = 0;
    while idx < args.len() {
        let tok = args[idx].as_str();
        if matches!(tok, "-r" | "--repo" | "-h" | "--hostname") {
            idx += 2;
            continue;
        }
        if tok.starts_with('-') {
            idx += 1;
            continue;
        }
        break;
    }

    if args.get(idx).map(String::as_str) != Some("pr") {
        return false;
    }
    idx += 1;

    while idx < args.len() {
        let tok = args[idx].as_str();
        if matches!(tok, "-r" | "--repo") {
            idx += 2;
            continue;
        }
        if tok.starts_with('-') {
            idx += 1;
            continue;
        }
        break;
    }

    let Some(subcmd) = args.get(idx).map(String::as_str) else {
        return false;
    };
    let rest = &args[idx + 1..];

    match subcmd {
        "create" => true,
        "view" | "reopen" | "ready" => !has_positional_gh_pr_target(rest),
        _ => false,
    }
}

fn has_positional_gh_pr_target(args: &[String]) -> bool {
    let mut idx = 0;
    while idx < args.len() {
        let tok = args[idx].as_str();
        if matches!(
            tok,
            "-q" | "--jq" | "-t" | "--template" | "--json" | "-r" | "--repo"
        ) {
            idx += 2;
            continue;
        }
        if tok.starts_with('-') {
            idx += 1;
            continue;
        }
        return true;
    }
    false
}

fn extract_command_from_value(val: &Value) -> Option<String> {
    if let Some(cmd_val) = val.get("command").or_else(|| val.get("cmd")) {
        match cmd_val {
            Value::String(s) if !s.trim().is_empty() => return Some(s.clone()),
            Value::Array(arr) => {
                let joined = arr
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" ");
                if !joined.trim().is_empty() {
                    return Some(joined);
                }
            }
            _ => {}
        }
    }

    for nested_key in ["arguments", "input", "args"] {
        if let Some(nested) = val.get(nested_key) {
            match nested {
                Value::String(s) => {
                    if let Ok(parsed) = serde_json::from_str::<Value>(s) {
                        if let Some(cmd) = extract_command_from_value(&parsed) {
                            return Some(cmd);
                        }
                    }
                }
                Value::Object(_) => {
                    if let Some(cmd) = extract_command_from_value(nested) {
                        return Some(cmd);
                    }
                }
                _ => {}
            }
        }
    }

    if let Some(state) = val.get("state") {
        if let Some(cmd) = extract_command_from_value(state) {
            return Some(cmd);
        }
    }

    if let Some(func) = val.get("function") {
        if let Some(cmd) = extract_command_from_value(func) {
            return Some(cmd);
        }
    }

    None
}

fn extract_tool_call_id(val: &Value) -> Option<String> {
    for key in ["id", "toolCallId", "tool_call_id", "tool_use_id", "call_id"] {
        if let Some(id) = val
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(id.to_string());
        }
    }
    None
}

fn collect_strings_from_tool_output(
    val: &Value,
    origin_repo: Option<(&str, &str)>,
    out: &mut Vec<String>,
    seen_lower: &mut HashSet<String>,
) {
    match val {
        Value::String(s) => {
            extract_pr_urls_from_text_into(s, origin_repo, out, seen_lower);
        }
        Value::Array(items) => {
            for item in items {
                collect_strings_from_tool_output(item, origin_repo, out, seen_lower);
            }
        }
        Value::Object(map) => {
            for key in [
                "aggregated_output",
                "output",
                "stdout",
                "stderr",
                "result",
                "content",
                "text",
                "details",
                "metadata",
            ] {
                if let Some(v) = map.get(key) {
                    collect_strings_from_tool_output(v, origin_repo, out, seen_lower);
                }
            }
        }
        _ => {}
    }
}

#[derive(Default)]
struct SessionPrScanState {
    pr_tool_call_ids: HashSet<String>,
    non_pr_tool_call_ids: HashSet<String>,
    last_tool_call_was_pr_cmd: bool,
}

impl SessionPrScanState {
    fn record_tool_call(&mut self, block: &Value) -> bool {
        let is_pr = extract_command_from_value(block).is_some_and(|cmd| is_pr_command(&cmd));
        self.last_tool_call_was_pr_cmd = is_pr;
        if let Some(id) = extract_tool_call_id(block) {
            if is_pr {
                self.non_pr_tool_call_ids.remove(&id);
                self.pr_tool_call_ids.insert(id);
            } else {
                self.pr_tool_call_ids.remove(&id);
                self.non_pr_tool_call_ids.insert(id);
            }
        }
        is_pr
    }

    fn should_scan_tool_result(&self, block: &Value) -> bool {
        if let Some(cmd) = extract_command_from_value(block) {
            return is_pr_command(&cmd);
        }
        if let Some(id) = extract_tool_call_id(block) {
            if self.pr_tool_call_ids.contains(&id) {
                return true;
            }
            if self.non_pr_tool_call_ids.contains(&id) {
                return false;
            }
        }
        if self.pr_tool_call_ids.is_empty() && self.non_pr_tool_call_ids.is_empty() {
            let tool_name = block
                .get("toolName")
                .or_else(|| block.get("tool_name"))
                .or_else(|| block.get("name"))
                .or_else(|| block.get("tool"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if matches!(
                tool_name.to_ascii_lowercase().as_str(),
                "read" | "edit" | "write" | "grep" | "rg" | "glob" | "find" | "ls" | "web_search"
            ) {
                return false;
            }
            return true;
        }
        self.last_tool_call_was_pr_cmd
    }
}

pub fn extract_pr_urls_from_session_jsonl(
    content: &str,
    origin_repo: Option<(&str, &str)>,
) -> Vec<String> {
    let mut urls = Vec::new();
    let mut seen_lower = HashSet::new();
    let mut state = SessionPrScanState::default();

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        collect_pr_urls_from_session_event(
            &val,
            origin_repo,
            &mut state,
            &mut urls,
            &mut seen_lower,
        );
    }

    urls
}

fn collect_pr_urls_from_session_event(
    val: &Value,
    origin_repo: Option<(&str, &str)>,
    state: &mut SessionPrScanState,
    out: &mut Vec<String>,
    seen_lower: &mut HashSet<String>,
) {
    let event_type = val.get("type").and_then(Value::as_str);

    // Codex JSONL events: `{"type":"item.completed"|"item.started","item":{...}}`
    if matches!(event_type, Some("item.completed" | "item.started")) {
        let Some(item) = val.get("item") else {
            return;
        };
        let item_type = item.get("type").and_then(Value::as_str);
        if item_type == Some("user_message")
            || item.get("role").and_then(Value::as_str) == Some("user")
        {
            state.last_tool_call_was_pr_cmd = false;
            return;
        }
        match item_type {
            Some("agent_message") => {
                if let Some(text) = item.get("text").and_then(Value::as_str) {
                    extract_pr_urls_from_text_into(text, origin_repo, out, seen_lower);
                }
            }
            Some(
                "command_execution" | "mcp_tool_call" | "tool_call" | "tool_use" | "function_call",
            ) if state.record_tool_call(item) => {
                collect_strings_from_tool_output(item, origin_repo, out, seen_lower);
            }
            _ => {}
        }
        return;
    }

    // OpenCode JSONL events with `part` or top-level `type == "text"`
    if let Some(part) = val.get("part") {
        if val.get("role").and_then(Value::as_str) == Some("user")
            || part.get("role").and_then(Value::as_str) == Some("user")
        {
            state.last_tool_call_was_pr_cmd = false;
            return;
        }
        let part_type = part.get("type").and_then(Value::as_str);
        if event_type == Some("text") || part_type == Some("text") {
            if let Some(text) = part
                .get("text")
                .or_else(|| val.get("text"))
                .and_then(Value::as_str)
            {
                extract_pr_urls_from_text_into(text, origin_repo, out, seen_lower);
            }
            return;
        }
        if matches!(
            event_type,
            Some("tool_use" | "tool" | "toolCall" | "tool_call" | "function_call")
        ) || matches!(
            part_type,
            Some("tool" | "tool_use" | "toolCall" | "tool_call" | "function_call")
        ) {
            let is_pr = state.record_tool_call(part) || state.record_tool_call(val);
            if is_pr {
                if let Some(part_state) = part.get("state") {
                    collect_strings_from_tool_output(part_state, origin_repo, out, seen_lower);
                }
                collect_strings_from_tool_output(part, origin_repo, out, seen_lower);
                collect_strings_from_tool_output(val, origin_repo, out, seen_lower);
            }
            return;
        }
        if matches!(event_type, Some("tool_result" | "toolResult"))
            || matches!(part_type, Some("tool_result" | "toolResult"))
        {
            if state.should_scan_tool_result(part) || state.should_scan_tool_result(val) {
                collect_strings_from_tool_output(part, origin_repo, out, seen_lower);
                collect_strings_from_tool_output(val, origin_repo, out, seen_lower);
            }
            return;
        }
    } else if event_type == Some("text") && val.get("message").is_none() {
        if val.get("role").and_then(Value::as_str) == Some("user") {
            state.last_tool_call_was_pr_cmd = false;
            return;
        }
        if let Some(text) = val.get("text").and_then(Value::as_str) {
            extract_pr_urls_from_text_into(text, origin_repo, out, seen_lower);
        }
        return;
    }

    if event_type == Some("result") {
        if let Some(res_text) = val.get("result").and_then(Value::as_str) {
            extract_pr_urls_from_text_into(res_text, origin_repo, out, seen_lower);
        }
        return;
    }

    if matches!(
        event_type,
        Some("toolCall" | "tool_use" | "tool" | "tool_call" | "function_call")
    ) {
        if state.record_tool_call(val) {
            collect_strings_from_tool_output(val, origin_repo, out, seen_lower);
        }
        return;
    }

    if matches!(
        event_type,
        Some("toolResult" | "tool_result" | "function_call_output")
    ) {
        if state.should_scan_tool_result(val) {
            collect_strings_from_tool_output(val, origin_repo, out, seen_lower);
        }
        return;
    }

    let msg = val.get("message").unwrap_or(val);
    let role = msg.get("role").and_then(Value::as_str).or(event_type);

    // Never scan `role == "user"` prompt text; only inspect explicit `tool_result` blocks
    // (such as Claude Code's tool result items) when they belong to a PR command.
    if role == Some("user") {
        let mut saw_tool_result = false;
        if let Some(Value::Array(items)) = msg.get("content") {
            for item in items {
                if matches!(
                    item.get("type").and_then(Value::as_str),
                    Some("tool_result" | "toolResult")
                ) {
                    saw_tool_result = true;
                    if state.should_scan_tool_result(item) {
                        collect_strings_from_tool_output(item, origin_repo, out, seen_lower);
                    }
                }
            }
        }
        if !saw_tool_result {
            state.last_tool_call_was_pr_cmd = false;
        }
        return;
    }

    if matches!(role, Some("toolResult" | "tool" | "tool_result")) {
        if state.should_scan_tool_result(msg) || state.should_scan_tool_result(val) {
            collect_strings_from_tool_output(msg, origin_repo, out, seen_lower);
        }
        return;
    }

    if role != Some("assistant") {
        return;
    }

    match msg.get("content") {
        Some(Value::String(text)) => {
            extract_pr_urls_from_text_into(text, origin_repo, out, seen_lower);
        }
        Some(Value::Array(items)) => {
            for item in items {
                match item.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(text) = item.get("text").and_then(Value::as_str) {
                            extract_pr_urls_from_text_into(text, origin_repo, out, seen_lower);
                        }
                    }
                    Some("toolCall" | "tool_use" | "tool" | "tool_call" | "function_call") => {
                        if state.record_tool_call(item) {
                            collect_strings_from_tool_output(item, origin_repo, out, seen_lower);
                        }
                    }
                    Some("tool_result" | "toolResult") if state.should_scan_tool_result(item) => {
                        collect_strings_from_tool_output(item, origin_repo, out, seen_lower);
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }

    if let Some(tool_calls) = msg.get("tool_calls").and_then(Value::as_array) {
        for tc in tool_calls {
            let target = tc.get("function").unwrap_or(tc);
            let is_pr = state.record_tool_call(tc) || state.record_tool_call(target);
            if let Some(id) = extract_tool_call_id(tc) {
                if is_pr {
                    state.non_pr_tool_call_ids.remove(&id);
                    state.pr_tool_call_ids.insert(id);
                } else {
                    state.pr_tool_call_ids.remove(&id);
                    state.non_pr_tool_call_ids.insert(id);
                }
            }
        }
    }
}

pub fn extract_pr_urls_from_log(content: &str, origin_repo: Option<(&str, &str)>) -> Vec<String> {
    let mut urls = Vec::new();
    let mut seen_lower = HashSet::new();
    let mut state = SessionPrScanState::default();

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('{') {
            if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
                collect_pr_urls_from_session_event(
                    &val,
                    origin_repo,
                    &mut state,
                    &mut urls,
                    &mut seen_lower,
                );
                continue;
            }
        }
        extract_pr_urls_from_text_into(trimmed, origin_repo, &mut urls, &mut seen_lower);
    }

    urls
}

pub fn extract_run_pr_urls_with_origin(
    config: &EffectiveConfig,
    origin_repo: Option<(&str, &str)>,
    receipt: &RunReceipt,
) -> Vec<String> {
    let mut urls = Vec::new();
    let mut seen_lower = HashSet::new();
    let mut has_artifact_source = false;

    if let Some(session_path) = resolve_session_jsonl_path(config, receipt) {
        if let Ok(session_raw) = fs::read_to_string(&session_path) {
            has_artifact_source = true;
            for url in extract_pr_urls_from_session_jsonl(&session_raw, origin_repo) {
                let key = url.to_ascii_lowercase();
                if seen_lower.insert(key) {
                    urls.push(url);
                }
            }
        }
    }

    if receipt.log_path.is_file() {
        if let Ok(log_raw) = fs::read_to_string(&receipt.log_path) {
            has_artifact_source = true;
            for url in extract_pr_urls_from_log(&log_raw, origin_repo) {
                let key = url.to_ascii_lowercase();
                if seen_lower.insert(key) {
                    urls.push(url);
                }
            }
        }
    }

    if let Some(ref summary) = receipt.summary {
        has_artifact_source = true;
        extract_pr_urls_from_text_into(summary, origin_repo, &mut urls, &mut seen_lower);
    }

    if !has_artifact_source {
        for existing in &receipt.pr_urls {
            push_unique_pr_url(&mut urls, &mut seen_lower, existing.clone(), origin_repo);
        }
    }

    urls
}

pub fn extract_run_pr_urls(
    config: &EffectiveConfig,
    git: &git_core::GitRunner,
    receipt: &RunReceipt,
) -> Vec<String> {
    let unfiltered = extract_run_pr_urls_with_origin(config, None, receipt);
    if unfiltered.is_empty() {
        return unfiltered;
    }
    let origin = resolve_origin_github_repo(git);
    match origin.as_ref() {
        Some((owner, repo)) => {
            let mut filtered = Vec::new();
            let mut seen_lower = HashSet::new();
            for url in unfiltered {
                extract_pr_urls_from_text_into(
                    &url,
                    Some((owner.as_str(), repo.as_str())),
                    &mut filtered,
                    &mut seen_lower,
                );
            }
            filtered
        }
        None => unfiltered,
    }
}

pub fn sync_receipt_pr_urls_with_origin(
    config: &EffectiveConfig,
    origin_repo: Option<(&str, &str)>,
    receipt: &mut RunReceipt,
) -> bool {
    let extracted = extract_run_pr_urls_with_origin(config, origin_repo, receipt);
    if receipt.pr_urls != extracted {
        receipt.pr_urls = extracted;
        true
    } else {
        false
    }
}

pub fn sync_receipt_pr_urls(
    config: &EffectiveConfig,
    git: &git_core::GitRunner,
    receipt: &mut RunReceipt,
) -> bool {
    let extracted = extract_run_pr_urls(config, git, receipt);
    if receipt.pr_urls != extracted {
        receipt.pr_urls = extracted;
        true
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_session_id_from_jsonl_supports_codex_and_opencode_and_rejects_traversal() {
        let codex_jsonl = concat!(
            r#"{"type":"thread.started","thread_id":"019c1234-5678-7000-8000-abcdef123456"}"#,
            "\n",
            r#"{"type":"turn.started"}"#,
            "\n"
        );
        assert_eq!(
            extract_session_id_from_jsonl(codex_jsonl).as_deref(),
            Some("019c1234-5678-7000-8000-abcdef123456")
        );

        let opencode_jsonl = concat!(
            r#"{"type":"step_start","sessionID":"ses_abc123_XYZ"}"#,
            "\n",
            r#"{"type":"text","sessionID":"ses_abc123_XYZ","part":{"type":"text","text":"done"}}"#,
            "\n"
        );
        assert_eq!(
            extract_session_id_from_jsonl(opencode_jsonl).as_deref(),
            Some("ses_abc123_XYZ")
        );

        let unsafe_jsonl = r#"{"type":"thread.started","thread_id":"../evil/path"}"#;
        assert_eq!(extract_session_id_from_jsonl(unsafe_jsonl), None);

        let non_start_thread_jsonl = r#"{"type":"item.completed","thread_id":"child_thread_99"}"#;
        assert_eq!(extract_session_id_from_jsonl(non_start_thread_jsonl), None);
    }

    #[test]
    fn test_format_session_jsonl_supports_codex_and_opencode_events() {
        let codex_jsonl = concat!(
            r#"{"type":"thread.started","thread_id":"019c0000-0000-7000-8000-000000000001"}"#,
            "\n",
            r#"{"type":"item.started","item":{"id":"item_1","type":"command_execution","command":"cargo test --workspace","status":"in_progress"}}"#,
            "\n",
            r#"{"type":"item.completed","item":{"id":"item_1","type":"command_execution","command":"cargo test --workspace","exit_code":0,"status":"completed"}}"#,
            "\n",
            r#"{"type":"item.completed","item":{"id":"item_2","type":"agent_message","text":"Codex finished running tests."}}"#,
            "\n",
        );
        assert_eq!(
            format_session_jsonl(codex_jsonl),
            "[bash] cargo test --workspace\nCodex finished running tests.\n"
        );

        let opencode_jsonl = concat!(
            r#"{"type":"step_start","sessionID":"ses_01"}"#,
            "\n",
            r#"{"type":"tool_use","sessionID":"ses_01","part":{"type":"tool","tool":"bash","state":{"status":"completed","input":{"command":"git status"}}}}"#,
            "\n",
            r#"{"type":"tool_use","sessionID":"ses_01","part":{"type":"tool","tool":"read","input":{"filePath":"crates/saisonnier/src/agent.rs"}}}"#,
            "\n",
            r#"{"type":"text","sessionID":"ses_01","part":{"type":"text","text":"OpenCode completed inspection."}}"#,
            "\n",
        );
        assert_eq!(
            format_session_jsonl(opencode_jsonl),
            concat!(
                "[bash] git status\n",
                "[read] crates/saisonnier/src/agent.rs\n",
                "OpenCode completed inspection.\n",
            )
        );
    }

    #[test]
    fn test_builtin_profiles_session_file_and_transcript_formatting_parity() {
        use crate::config::BUILTIN_PROFILE_SLUGS;
        use crate::store::RunStatus;

        struct AgentSessionParityCase<'a> {
            slug: &'a str,
            sample_jsonl: &'a str,
            expected_formatted: &'a str,
            expected_summary: &'a str,
            expected_extracted_session_id: Option<&'a str>,
        }

        let cases = [
            AgentSessionParityCase {
                slug: "claude",
                sample_jsonl: concat!(
                    r#"{"type":"user","message":{"role":"user","content":"Run tests"}}"#,
                    "\n",
                    r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","name":"bash","input":{"command":"cargo test --workspace"}},{"type":"text","text":"Claude Code finished parity check."}]}}"#,
                    "\n",
                ),
                expected_formatted:
                    "[bash] cargo test --workspace\nClaude Code finished parity check.\n",
                expected_summary: "Claude Code finished parity check.",
                expected_extracted_session_id: None,
            },
            AgentSessionParityCase {
                slug: "codex",
                sample_jsonl: concat!(
                    r#"{"type":"thread.started","thread_id":"019c0000-0000-7000-8000-000000000099"}"#,
                    "\n",
                    r#"{"type":"item.started","item":{"id":"item_1","type":"command_execution","command":"cargo test --workspace","status":"in_progress"}}"#,
                    "\n",
                    r#"{"type":"item.completed","item":{"id":"item_1","type":"command_execution","command":"cargo test --workspace","exit_code":0,"status":"completed"}}"#,
                    "\n",
                    r#"{"type":"item.completed","item":{"id":"item_2","type":"agent_message","text":"Codex finished parity check."}}"#,
                    "\n",
                ),
                expected_formatted: "[bash] cargo test --workspace\nCodex finished parity check.\n",
                expected_summary: "Codex finished parity check.",
                expected_extracted_session_id: Some("019c0000-0000-7000-8000-000000000099"),
            },
            AgentSessionParityCase {
                slug: "opencode",
                sample_jsonl: concat!(
                    r#"{"type":"step_start","sessionID":"ses_parity_0001"}"#,
                    "\n",
                    r#"{"type":"tool_use","sessionID":"ses_parity_0001","part":{"type":"tool","tool":"bash","state":{"status":"completed","input":{"command":"cargo test --workspace"}}}}"#,
                    "\n",
                    r#"{"type":"text","sessionID":"ses_parity_0001","part":{"type":"text","text":"OpenCode finished parity check."}}"#,
                    "\n",
                ),
                expected_formatted:
                    "[bash] cargo test --workspace\nOpenCode finished parity check.\n",
                expected_summary: "OpenCode finished parity check.",
                expected_extracted_session_id: Some("ses_parity_0001"),
            },
            AgentSessionParityCase {
                slug: "pi",
                sample_jsonl: concat!(
                    r#"{"type":"session","id":"00000000-0000-4000-8000-000000000001"}"#,
                    "\n",
                    r#"{"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","name":"bash","arguments":{"command":"cargo test --workspace"}},{"type":"text","text":"Pi finished parity check."}]}}"#,
                    "\n",
                ),
                expected_formatted: "[bash] cargo test --workspace\nPi finished parity check.\n",
                expected_summary: "Pi finished parity check.",
                expected_extracted_session_id: None,
            },
            AgentSessionParityCase {
                slug: "vibe",
                sample_jsonl: concat!(
                    r#"{"role":"user","content":"Run tests"}"#,
                    "\n",
                    r#"{"role":"assistant","content":"","tool_calls":[{"id":"call_1","type":"function","function":{"name":"bash","arguments":"{\"command\":\"cargo test --workspace\"}"}}]}"#,
                    "\n",
                    r#"{"role":"assistant","content":"Mistral Vibe finished parity check."}"#,
                    "\n",
                ),
                expected_formatted:
                    "[bash] cargo test --workspace\nMistral Vibe finished parity check.\n",
                expected_summary: "Mistral Vibe finished parity check.",
                expected_extracted_session_id: None,
            },
        ];

        let cfg = EffectiveConfig::default();
        let case_slugs: Vec<&str> = cases.iter().map(|c| c.slug).collect();
        let builtin_slugs: Vec<&str> = cfg.profiles.keys().map(String::as_str).collect();
        assert_eq!(case_slugs, BUILTIN_PROFILE_SLUGS);
        assert_eq!(case_slugs, builtin_slugs);

        for case in &cases {
            let tmp = tempfile::tempdir().unwrap();
            let expand_ctx = PathExpandContext::for_home(tmp.path());
            let run_id = format!("20261130-0001-{}", case.slug);
            let session_id = format!("session_{}_0001", case.slug);
            let session_path = tmp
                .path()
                .join(".git")
                .join("vignoble")
                .join("runs")
                .join(format!("{}.session.jsonl", run_id));

            let receipt = RunReceipt {
                profile: case.slug.to_string(),
                prompt_file: tmp.path().join("prompt.md"),
                log_path: tmp.path().join("output.log"),
                session_path: session_path.clone(),
                session_id: session_id.clone(),
                ..RunReceipt::sample_for_test(
                    &run_id,
                    "syrah",
                    &format!("saisonnier/{}", run_id),
                    RunStatus::Running,
                )
            };

            assert!(
                resolve_session_jsonl_path_with_context(&cfg, &receipt, &expand_ctx).is_none(),
                "{} resolved session file before transcript existed",
                case.slug
            );

            let pattern = cfg.profiles[case.slug]
                .session_file
                .as_deref()
                .expect("built-in profile must have session_file");
            let expected_path = if pattern == "{session_path}" {
                session_path.clone()
            } else {
                let rel = pattern
                    .replace("${CLAUDE_CONFIG_DIR:-~/.claude}", ".claude")
                    .replace('*', "project-hash")
                    .replace("{session_id}", &session_id);
                tmp.path().join(rel)
            };

            fs::create_dir_all(expected_path.parent().unwrap()).unwrap();
            fs::write(&expected_path, case.sample_jsonl).unwrap();

            let resolved = resolve_session_jsonl_path_with_context(&cfg, &receipt, &expand_ctx)
                .unwrap_or_else(|| panic!("{} failed to resolve session_file", case.slug));
            assert_eq!(resolved, expected_path, "{} resolved wrong path", case.slug);

            let raw_transcript = fs::read_to_string(&resolved).unwrap();
            assert_eq!(
                format_session_jsonl(&raw_transcript),
                case.expected_formatted,
                "{} formatted session JSONL mismatch",
                case.slug
            );
            assert_eq!(
                extract_summary_from_session_jsonl(&raw_transcript).as_deref(),
                Some(case.expected_summary),
                "{} extracted summary mismatch",
                case.slug
            );
            assert_eq!(
                extract_session_id_from_jsonl(&raw_transcript).as_deref(),
                case.expected_extracted_session_id,
                "{} extracted session_id mismatch",
                case.slug
            );
        }
    }

    #[test]
    fn test_extract_summary_from_session_jsonl_preserves_multiline_final_assistant_message() {
        let pi_jsonl = concat!(
            r#"{"type":"session","id":"00000000-0000-4000-8000-000000000001"}"#,
            "\n",
            r#"{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"Initial plan:\n1. Inspect\n2. Edit"},{"type":"toolCall","name":"bash","arguments":{"command":"cargo test"}}]}}"#,
            "\n",
            r#"{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"Completed work:\n- Added foldable summary card\n- Preserved multi-line worker summary\n\nAll tests pass."}]}}"#,
            "\n",
        );
        assert_eq!(
            extract_summary_from_session_jsonl(pi_jsonl).as_deref(),
            Some(
                "Completed work:\n- Added foldable summary card\n- Preserved multi-line worker summary\n\nAll tests pass."
            )
        );

        let multi_chunk_jsonl = concat!(
            r#"{"type":"step_start","sessionID":"ses_1"}"#,
            "\n",
            r#"{"type":"tool_use","sessionID":"ses_1","part":{"type":"tool","tool":"read","state":{"input":{"path":"README.md"}}}}"#,
            "\n",
            r#"{"type":"text","sessionID":"ses_1","part":{"type":"text","text":"Summary paragraph 1"}}"#,
            "\n",
            r#"{"type":"text","sessionID":"ses_1","part":{"type":"text","text":"- Bullet A\n- Bullet B"}}"#,
            "\n",
        );
        assert_eq!(
            extract_summary_from_session_jsonl(multi_chunk_jsonl).as_deref(),
            Some("Summary paragraph 1\n- Bullet A\n- Bullet B")
        );

        let multi_turn_jsonl = concat!(
            r#"{"type":"user","message":{"role":"user","content":"First prompt"}}"#,
            "\n",
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"First turn summary"}]}}"#,
            "\n",
            r#"{"type":"user","message":{"role":"user","content":"Second prompt"}}"#,
            "\n",
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Second turn line 1\nSecond turn line 2"}]}}"#,
            "\n",
        );
        assert_eq!(
            extract_summary_from_session_jsonl(multi_turn_jsonl).as_deref(),
            Some("Second turn line 1\nSecond turn line 2")
        );

        let tool_only_jsonl = concat!(
            r#"{"type":"user","message":{"role":"user","content":"Run cargo check"}}"#,
            "\n",
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","name":"bash","input":{"command":"cargo check"}}]}}"#,
            "\n",
        );
        assert_eq!(
            extract_trailing_assistant_summary_from_session_jsonl(tool_only_jsonl),
            None
        );
        assert_eq!(
            extract_summary_from_session_jsonl(tool_only_jsonl).as_deref(),
            Some("[bash] cargo check")
        );

        let trailing_boundary_jsonl = concat!(
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Earlier assistant message"}]}}"#,
            "\n",
            r#"{"type":"turn.started"}"#,
            "\n",
        );
        assert_eq!(
            extract_trailing_assistant_summary_from_session_jsonl(trailing_boundary_jsonl),
            None
        );
        assert_eq!(
            extract_summary_from_session_jsonl(trailing_boundary_jsonl).as_deref(),
            Some("Earlier assistant message")
        );

        let subagent_completed_jsonl = concat!(
            r#"{"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","id":"c1","name":"subagent","arguments":{"agent":"worker","label":"Implement feature","task":"Detailed prompt..."}}]}}"#,
            "\n",
            r#"{"type":"message","message":{"role":"toolResult","toolCallId":"c1","toolName":"subagent","content":[{"type":"text","text":"Subagent finished"}]}}"#,
            "\n",
            r#"{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"Parent conclusion:\nAll subagent tasks verified."}]}}"#,
            "\n",
        );
        assert_eq!(
            extract_trailing_assistant_summary_from_session_jsonl(subagent_completed_jsonl)
                .as_deref(),
            Some("Parent conclusion:\nAll subagent tasks verified.")
        );
        assert_eq!(
            extract_summary_from_session_jsonl(subagent_completed_jsonl).as_deref(),
            Some("Parent conclusion:\nAll subagent tasks verified.")
        );

        let subagent_in_flight_jsonl = concat!(
            r#"{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"Delegating to worker..."}]}}"#,
            "\n",
            r#"{"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","id":"c1","name":"subagent","arguments":{"agent":"worker","label":"Implement SSH SIGINT & log detach","task":"Full instructions..."}}]}}"#,
            "\n",
        );
        assert_eq!(
            extract_trailing_assistant_summary_from_session_jsonl(subagent_in_flight_jsonl),
            None
        );
        assert_eq!(
            extract_summary_from_session_jsonl(subagent_in_flight_jsonl).as_deref(),
            Some("[subagent:worker] Implement SSH SIGINT & log detach")
        );
    }

    #[test]
    fn test_format_session_jsonl_with_companion_interleaves_pi_and_claude_subagents() {
        let tmp = tempfile::tempdir().unwrap();

        // 1. Pi session with two subagent launches, a management status call, out-of-order IDs correlated by suffix,
        //    an in-flight subagent correlated chronologically, and unsafe/symlink entries ignored.
        let pi_runs_dir = tmp.path().join("runs");
        fs::create_dir_all(&pi_runs_dir).unwrap();
        let pi_run_id = "20261204-0001-pi";
        let pi_session_path = pi_runs_dir.join(format!("{}.session.jsonl", pi_run_id));
        let pi_companion_dir = pi_runs_dir.join(format!("{}.session", pi_run_id));

        let sub_worker_dir = pi_companion_dir.join("worker-b/run-0");
        let sub_explorer_dir = pi_companion_dir.join("explorer-a/run-0");
        let sub_inflight_dir = pi_companion_dir.join("reviewer-c/run-0");
        fs::create_dir_all(&sub_worker_dir).unwrap();
        fs::create_dir_all(&sub_explorer_dir).unwrap();
        fs::create_dir_all(&sub_inflight_dir).unwrap();

        fs::write(
            sub_explorer_dir.join("session.jsonl"),
            concat!(
                r#"{"type":"session","id":"exp1","timestamp":"2026-12-04T10:00:01Z"}"#,
                "\n",
                r#"{"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","name":"grep","arguments":{"pattern":"format_session_jsonl"}}]}}"#,
                "\n",
                r#"{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"Found target in agent.rs\n\nReady for worker."}]}}"#,
                "\n",
            ),
        )
        .unwrap();

        fs::write(
            sub_worker_dir.join("session.jsonl"),
            concat!(
                r#"{"type":"session","id":"wrk1","timestamp":"2026-12-04T10:00:02Z"}"#,
                "\n",
                r#"{"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","name":"edit","arguments":{"path":"crates/saisonnier/src/agent.rs"}}]}}"#,
                "\n",
                r#"{"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","name":"bash","arguments":{"command":"cargo test"}}]}}"#,
                "\n",
            ),
        )
        .unwrap();

        fs::write(
            sub_inflight_dir.join("session.jsonl"),
            concat!(
                r#"{"type":"session","id":"rev1","timestamp":"2026-12-04T10:00:03Z"}"#,
                "\n",
                r#"{"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","name":"read","arguments":{"path":"CHANGELOG.md"}}]}}"#,
                "\n",
            ),
        )
        .unwrap();

        // Unsafe directory names and symlinks must be skipped.
        let unsafe_dir = pi_companion_dir.join("bad.name/run-0");
        fs::create_dir_all(&unsafe_dir).unwrap();
        fs::write(
            unsafe_dir.join("session.jsonl"),
            r#"{"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","name":"bash","arguments":{"command":"echo should_not_appear"}}]}}"#,
        )
        .unwrap();
        #[cfg(unix)]
        {
            let outside_target = tmp.path().join("outside.jsonl");
            fs::write(
                &outside_target,
                r#"{"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","name":"bash","arguments":{"command":"echo symlink_leak"}}]}}"#,
            )
            .unwrap();
            let symlink_run_dir = pi_companion_dir.join("symlink-sub/run-0");
            fs::create_dir_all(&symlink_run_dir).unwrap();
            std::os::unix::fs::symlink(&outside_target, symlink_run_dir.join("session.jsonl"))
                .unwrap();
        }

        let pi_parent_raw = concat!(
            r#"{"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","id":"call_1","name":"subagent","arguments":{"agent":"explorer","label":"Locate log formatting","task":"Long explorer task..."}}]}}"#,
            "\n",
            r#"{"type":"message","message":{"role":"toolResult","toolCallId":"call_1","toolName":"subagent","content":[{"type":"text","text":"Transcript saved to /old/path/20261204-0001-pi.session/explorer-a/run-0/session.jsonl"}]}}"#,
            "\n",
            r#"{"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","id":"call_status","name":"subagent","arguments":{"action":"status","id":"explorer-a"}}]}}"#,
            "\n",
            r#"{"type":"message","message":{"role":"toolResult","toolCallId":"call_status","toolName":"subagent","content":[{"type":"text","text":"status for /etc/passwd and explorer-a/run-0/session.jsonl"}]}}"#,
            "\n",
            r#"{"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","id":"call_2","name":"subagent","arguments":{"action":"run","agent":"worker","label":"Implement subagent interleaving","task":"Long worker task..."}}]}}"#,
            "\n",
            r#"{"type":"message","message":{"role":"toolResult","toolCallId":"call_2","toolName":"subagent","content":[{"type":"text","text":"Completed run worker-b/run-0/session.jsonl"}]}}"#,
            "\n",
            r#"{"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","id":"call_3","name":"subagent","arguments":{"agent":"reviewer","label":"Verify changes"}}]}}"#,
            "\n",
        );
        fs::write(&pi_session_path, pi_parent_raw).unwrap();

        let formatted_pi =
            format_session_jsonl_with_companion(pi_parent_raw, &pi_session_path, "pi-session-1");
        assert_eq!(
            formatted_pi,
            concat!(
                "[subagent:explorer] Locate log formatting\n",
                "  [grep] format_session_jsonl\n",
                "  Found target in agent.rs\n",
                "\n",
                "  Ready for worker.\n",
                "[subagent] status explorer-a\n",
                "[subagent:worker] Implement subagent interleaving\n",
                "  [edit] crates/saisonnier/src/agent.rs\n",
                "  [bash] cargo test\n",
                "[subagent:reviewer] Verify changes\n",
                "  [read] CHANGELOG.md\n",
            )
        );

        // 2. Claude Code session with `<session_id>/subagents/*.jsonl`.
        let claude_dir = tmp.path().join("claude-project");
        let claude_sid = "00000000-0000-4000-8000-000000000777";
        let claude_session_path = claude_dir.join(format!("{}.jsonl", claude_sid));
        let claude_subagents_dir = claude_dir.join(claude_sid).join("subagents");
        fs::create_dir_all(&claude_subagents_dir).unwrap();

        fs::write(
            claude_subagents_dir.join("agent-1.jsonl"),
            concat!(
                r#"{"type":"assistant","timestamp":"2026-12-04T11:00:01Z","message":{"role":"assistant","content":[{"type":"tool_use","name":"Read","input":{"file_path":"src/main.rs"}}]}}"#,
                "\n",
                r#"{"type":"assistant","timestamp":"2026-12-04T11:00:02Z","message":{"role":"assistant","content":[{"type":"text","text":"Inspected main.rs."}]}}"#,
                "\n",
            ),
        )
        .unwrap();

        let claude_parent_raw = concat!(
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"Task","input":{"subagent_type":"Explore","description":"Inspect main.rs","prompt":"Read src/main.rs and summarize"}}]}}"#,
            "\n",
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"Inspected main.rs."}]}}"#,
            "\n",
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"All done."}]}}"#,
            "\n",
        );
        fs::write(&claude_session_path, claude_parent_raw).unwrap();

        let formatted_claude = format_session_jsonl_with_companion(
            claude_parent_raw,
            &claude_session_path,
            claude_sid,
        );
        assert_eq!(
            formatted_claude,
            concat!(
                "[subagent:Explore] Inspect main.rs\n",
                "  [Read] src/main.rs\n",
                "  Inspected main.rs.\n",
                "All done.\n",
            )
        );

        // Unsafe session_id is rejected before traversing `<parent_dir>/<session_id>/subagents`.
        assert_eq!(
            discover_companion_subagent_files(&claude_dir.join("other.jsonl"), "../evil"),
            Vec::new()
        );
    }

    #[test]
    fn test_extract_pr_urls_normalizes_pull_and_pulls_and_strips_suffixes_and_deduplicates() {
        let text = concat!(
            "Created [PR #123](https://github.com/themouette/vignoble/pulls/123/files?diff=split#L10).\n",
            "Updated commits at <https://github.com/themouette/vignoble/pull/123/commits>, ",
            "and follow-up (https://www.github.com/themouette/vignoble/pulls/456#issuecomment-99)!\n",
            "Ignore branch compare https://github.com/themouette/vignoble/pull/new/feat-x ",
            "and issue https://github.com/themouette/vignoble/issues/789 ",
            "and invalid https://github.com/themouette/vignoble/pull/123abc.\n",
        );

        assert_eq!(
            extract_pr_urls_from_text(text, None),
            vec![
                "https://github.com/themouette/vignoble/pull/123".to_string(),
                "https://github.com/themouette/vignoble/pull/456".to_string(),
            ]
        );
    }

    #[test]
    fn test_extract_pr_urls_from_session_jsonl_ignores_user_prompts_and_non_pr_tool_outputs() {
        let jsonl = concat!(
            // 1. User prompt mentioning a PR URL (must be ignored across all agent schemas).
            r#"{"type":"message","message":{"role":"user","content":[{"type":"text","text":"See https://github.com/themouette/vignoble/pull/10 for background."}]}}"#,
            "\n",
            r#"{"type":"user","message":{"role":"user","content":"Also ignore https://github.com/themouette/vignoble/pulls/11"}}"#,
            "\n",
            r#"{"role":"user","content":"And ignore https://github.com/themouette/vignoble/pull/12"}"#,
            "\n",
            r#"{"type":"item.completed","item":{"id":"u1","type":"user_message","text":"Ignore https://github.com/themouette/vignoble/pull/13"}}"#,
            "\n",
            // 2. Non-PR tool calls (`read`, `gh pr list`, `gh pr status`, `gh pr view <num>`, `gh pr edit <num>`)
            //    whose results contain unrelated PR URLs (must be ignored).
            r#"{"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","id":"call_read","name":"read","arguments":{"path":"CHANGELOG.md"}}]}}"#,
            "\n",
            r#"{"type":"message","message":{"role":"toolResult","toolCallId":"call_read","toolName":"read","content":[{"type":"text","text":"Historical PR https://github.com/themouette/vignoble/pull/20"}]}}"#,
            "\n",
            r#"{"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","id":"call_pr_list","name":"bash","arguments":{"command":"gh pr list --state all --limit 25 --json number,title,url"}}]}}"#,
            "\n",
            r#"{"type":"message","message":{"role":"toolResult","toolCallId":"call_pr_list","toolName":"bash","content":[{"type":"text","text":"[{\"url\":\"https://github.com/themouette/vignoble/pull/49\"},{\"url\":\"https://github.com/themouette/vignoble/pull/48\"}]"}]}}"#,
            "\n",
            r#"{"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","id":"call_pr_view_other","name":"bash","arguments":{"command":"gh pr view 47 --json body -q .body && gh pr edit 47 --body 'updated'"}}]}}"#,
            "\n",
            r#"{"type":"message","message":{"role":"toolResult","toolCallId":"call_pr_view_other","toolName":"bash","content":[{"type":"text","text":"gh event listen --resource https://github.com/themouette/vignoble/pull/47\n"}]}}"#,
            "\n",
            r#"{"type":"tool_use","sessionID":"ses_1","part":{"type":"tool","tool":"bash","state":{"status":"completed","input":{"command":"gh pr status"},"output":"https://github.com/themouette/vignoble/pull/21"}}}"#,
            "\n",
            // 3. Pi `gh pr create` tool call and `toolResult` output (must be extracted).
            r#"{"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","id":"call_pr","name":"bash","arguments":{"command":"gh pr create --fill"}}]}}"#,
            "\n",
            r#"{"type":"message","message":{"role":"toolResult","toolCallId":"call_pr","toolName":"bash","content":[{"type":"text","text":"https://github.com/themouette/vignoble/pulls/101\n"}]}}"#,
            "\n",
            // 4. Claude `tool_use` (`git push`) and `tool_result` inside `role == "user"` (must be extracted).
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_push","name":"Bash","input":{"command":"git push -u origin feat/pr"}}]}}"#,
            "\n",
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_push","content":"remote: https://github.com/themouette/vignoble/pull/102/files\n"}]}}"#,
            "\n",
            // 5. Codex `command_execution` (`gh pr view` on current branch) and `agent_message` (must be extracted).
            r#"{"type":"item.completed","item":{"id":"cmd_1","type":"command_execution","command":"gh pr view --json url","aggregated_output":"{\"url\":\"https://github.com/themouette/vignoble/pulls/103\"}"}}"#,
            "\n",
            // 6. OpenCode `tool_use` (`gh pr create`) and `text` part (must be extracted).
            r#"{"type":"tool_use","sessionID":"ses_1","part":{"type":"tool","tool":"bash","state":{"status":"completed","input":{"command":"gh pr create --draft"},"output":"https://github.com/themouette/vignoble/pull/104/commits"}}}"#,
            "\n",
            r#"{"type":"text","sessionID":"ses_1","part":{"type":"text","text":"All done! Summary: https://github.com/themouette/vignoble/pull/105."}}"#,
            "\n",
            // 7. Mistral Vibe `tool_calls` (`gh pr create`) and `role == "tool"` result (must be extracted).
            r#"{"role":"assistant","content":"","tool_calls":[{"id":"call_vibe_pr","type":"function","function":{"name":"bash","arguments":"{\"command\":\"gh pr create --fill\"}"}}]}"#,
            "\n",
            r#"{"role":"tool","tool_call_id":"call_vibe_pr","content":"https://github.com/themouette/vignoble/pull/106\n"}"#,
            "\n",
        );

        assert_eq!(
            extract_pr_urls_from_session_jsonl(jsonl, None),
            vec![
                "https://github.com/themouette/vignoble/pull/101".to_string(),
                "https://github.com/themouette/vignoble/pull/102".to_string(),
                "https://github.com/themouette/vignoble/pull/103".to_string(),
                "https://github.com/themouette/vignoble/pull/104".to_string(),
                "https://github.com/themouette/vignoble/pull/105".to_string(),
                "https://github.com/themouette/vignoble/pull/106".to_string(),
            ]
        );
    }

    #[test]
    fn test_parse_github_owner_repo_and_origin_filtering() {
        assert_eq!(
            parse_github_owner_repo("git@github.com:TheMouette/Vignoble.git"),
            Some(("TheMouette".to_string(), "Vignoble".to_string()))
        );
        assert_eq!(
            parse_github_owner_repo("https://github.com/themouette/vignoble.git/"),
            Some(("themouette".to_string(), "vignoble".to_string()))
        );
        assert_eq!(
            parse_github_owner_repo("ssh://git@github.com/themouette/vignoble"),
            Some(("themouette".to_string(), "vignoble".to_string()))
        );
        assert_eq!(
            parse_github_owner_repo("https://gitlab.com/themouette/vignoble.git"),
            None
        );
        assert_eq!(parse_github_owner_repo("/tmp/local/repo.git"), None);

        let mixed = concat!(
            "External reference https://github.com/other-org/other-repo/pull/999\n",
            "Target PR https://github.com/TheMouette/Vignoble/pulls/55/files\n",
        );
        assert_eq!(
            extract_pr_urls_from_text(mixed, Some(("themouette", "vignoble"))),
            vec!["https://github.com/TheMouette/Vignoble/pull/55".to_string()]
        );
    }

    #[test]
    fn test_live_reconciliation_and_completion_persist_pr_urls() {
        use crate::commands::{exec, reconcile_running_receipts_with_inline, ExecutionContext};
        use crate::config::CommandSpec;
        use crate::store::{RunStatus, VignobleStore};
        use git_core::GitRunner;
        use std::process::Command;

        let tmp = tempfile::tempdir().unwrap();
        let repo_dir = tmp.path().join("repo");
        fs::create_dir_all(&repo_dir).unwrap();

        let run_git = |args: &[&str]| {
            let output = Command::new("git")
                .arg("-c")
                .arg("commit.gpgsign=false")
                .current_dir(&repo_dir)
                .args(args)
                .env("GIT_AUTHOR_NAME", "Test User")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Test User")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&output.stderr)
            );
        };
        run_git(&["init", "-b", "main"]);
        run_git(&["config", "user.email", "test@example.com"]);
        run_git(&["config", "user.name", "Test"]);
        run_git(&["config", "commit.gpgsign", "false"]);
        run_git(&[
            "remote",
            "add",
            "origin",
            "https://github.com/themouette/vignoble.git",
        ]);
        fs::write(repo_dir.join("README.md"), "init\n").unwrap();
        run_git(&["add", "."]);
        run_git(&["commit", "-m", "initial"]);

        let wt_dir = tmp.path().join("syrah");
        let wt_str = wt_dir.to_string_lossy().to_string();
        run_git(&["worktree", "add", "--detach", &wt_str]);

        let git = GitRunner::new(&repo_dir, false);
        let main_repo_root = git.main_repo_root().unwrap();
        let common_dir = git.git_common_dir().unwrap();
        let store = VignobleStore::from_git_common_dir(&common_dir);
        store.ensure_dirs().unwrap();

        let mut config = EffectiveConfig::default();
        config.hooks.on_completed = Some(CommandSpec::Shell(
            "echo 'Hook PR: https://github.com/themouette/vignoble/pulls/202/files'".to_string(),
        ));
        if let Some(pi_profile) = config.profiles.get_mut("pi") {
            pi_profile.run = Some(CommandSpec::Shell(
                concat!(
                    "git -C \"$SAISONNIER_WORKTREE_PATH\" commit --allow-empty -m 'work' >/dev/null && ",
                    "printf '%s\\n' ",
                    "'{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"Ignore https://github.com/themouette/vignoble/pull/1\"}]}}' ",
                    "'{\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"Created https://github.com/themouette/vignoble/pulls/201 and ignored https://github.com/other/repo/pull/999\"}]}}' ",
                    "> \"$SAISONNIER_SESSION_PATH\""
                )
                .to_string(),
            ));
        }

        let ctx = ExecutionContext {
            git,
            main_repo_root,
            repo_name: "vignoble".to_string(),
            store: store.clone(),
            config,
        };

        // 1. Live active run reconciliation extracts and persists `pr_urls` while `Running`.
        let live_run_id = "20261201-0001-live";
        let mut live_receipt = RunReceipt {
            task_id: "20261201-0001-task".to_string(),
            base: Some("main".to_string()),
            prompt_file: store.prompt_path(live_run_id),
            log_path: store.log_path(live_run_id),
            session_path: store.session_path(live_run_id),
            pid: Some(std::process::id()),
            started_at: "2026-12-01T00:00:00Z".to_string(),
            pr_urls: vec!["https://github.com/themouette/vignoble/pull/49".to_string()],
            ..RunReceipt::sample_for_test(live_run_id, "syrah", "feat/live", RunStatus::Running)
        };
        fs::write(
            &live_receipt.session_path,
            concat!(
                r#"{"type":"message","message":{"role":"user","content":[{"type":"text","text":"Prompt https://github.com/themouette/vignoble/pull/9"}]}}"#,
                "\n",
                r#"{"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","id":"call_list","name":"bash","arguments":{"command":"gh pr list --state all --limit 25 --json url"}}]}}"#,
                "\n",
                r#"{"type":"message","message":{"role":"toolResult","toolCallId":"call_list","toolName":"bash","content":[{"type":"text","text":"[{\"url\":\"https://github.com/themouette/vignoble/pull/49\"}]"}]}}"#,
                "\n",
                r#"{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"Opened https://github.com/themouette/vignoble/pulls/150/commits"}]}}"#,
                "\n",
            ),
        )
        .unwrap();
        store.write_receipt(&live_receipt).unwrap();

        reconcile_running_receipts_with_inline(&ctx, true).unwrap();
        let reloaded_live = store.read_receipt(live_run_id).unwrap();
        assert_eq!(reloaded_live.status, RunStatus::Running);
        assert_eq!(
            reloaded_live.pr_urls,
            vec!["https://github.com/themouette/vignoble/pull/150".to_string()]
        );

        // Mark `live_receipt` finished so `syrah` can be used for completion + hook execution.
        live_receipt.status = RunStatus::Completed;
        live_receipt.pr_urls = reloaded_live.pr_urls;
        store.write_receipt(&live_receipt).unwrap();

        // 2. Completion in `execute_run` + `on_completed` hook persists both session and hook PR URLs.
        let exec_run_id = "20261201-0002-exec";
        let start_sha = git_core::worktree::worktree_head_sha(&ctx.git, &wt_dir).unwrap();
        git_core::worktree::lock_worktree(
            &ctx.git,
            &wt_dir,
            Some(&format!("saisonnier:{} (feat/exec)", exec_run_id)),
        )
        .unwrap();
        git_core::worktree::checkout_branch_in_worktree(
            &ctx.git,
            &wt_dir,
            "feat/exec",
            true,
            Some("main"),
        )
        .unwrap();
        let prompt_path = store.write_prompt(exec_run_id, "Create PR").unwrap();
        let exec_receipt = RunReceipt {
            task_id: "20261201-0002-task".to_string(),
            base: Some("main".to_string()),
            start_sha,
            prompt_file: prompt_path,
            log_path: store.log_path(exec_run_id),
            session_path: store.session_path(exec_run_id),
            session_id: "00000000-0000-4000-8000-000000000002".to_string(),
            pid: Some(std::process::id()),
            started_at: "2026-12-01T00:01:00Z".to_string(),
            ..RunReceipt::sample_for_test(exec_run_id, "syrah", "feat/exec", RunStatus::Running)
        };
        store.write_receipt(&exec_receipt).unwrap();

        exec::execute_run(&ctx, exec_run_id, true).unwrap();
        let completed = store.read_receipt(exec_run_id).unwrap();
        assert_eq!(completed.status, RunStatus::Completed);
        assert_eq!(
            completed.pr_urls,
            vec![
                "https://github.com/themouette/vignoble/pull/201".to_string(),
                "https://github.com/themouette/vignoble/pull/202".to_string(),
            ]
        );

        // 3. Reconciliation skips transcript and log rescans for terminal receipts.
        fs::write(
            &completed.session_path,
            concat!(
                r#"{"type":"thread.started","thread_id":"019c9999-0000-7000-8000-000000000999"}"#,
                "\n",
                r#"{"type":"item.completed","item":{"id":"item_9","type":"agent_message","text":"Late https://github.com/themouette/vignoble/pull/999"}}"#,
                "\n",
            ),
        )
        .unwrap();
        fs::write(
            &completed.log_path,
            "Late log https://github.com/themouette/vignoble/pull/998\n",
        )
        .unwrap();

        for (idx, status) in [
            RunStatus::NoChanges,
            RunStatus::Failed,
            RunStatus::Cancelled,
            RunStatus::Crashed,
        ]
        .into_iter()
        .enumerate()
        {
            let term_id = format!("20261201-0003-term{}", idx);
            let term_receipt = RunReceipt {
                task_id: format!("{}-task", term_id),
                base: Some("main".to_string()),
                prompt_file: store.prompt_path(&term_id),
                log_path: store.log_path(&term_id),
                session_path: store.session_path(&term_id),
                session_id: format!("initial-session-{}", idx),
                started_at: "2026-12-01T00:02:00Z".to_string(),
                finished_at: Some("2026-12-01T00:02:05Z".to_string()),
                ..RunReceipt::sample_for_test(&term_id, "syrah", "feat/term", status)
            };
            fs::write(
                &term_receipt.session_path,
                concat!(
                    r#"{"type":"thread.started","thread_id":"019c8888-0000-7000-8000-000000000888"}"#,
                    "\n",
                    r#"{"type":"item.completed","item":{"id":"item_8","type":"agent_message","text":"Opened https://github.com/themouette/vignoble/pull/888"}}"#,
                    "\n",
                ),
            )
            .unwrap();
            store.write_receipt(&term_receipt).unwrap();
        }

        let reconciled_terminal = reconcile_running_receipts_with_inline(&ctx, true).unwrap();
        assert_eq!(reconciled_terminal, 0);
        let completed_after = store.read_receipt(exec_run_id).unwrap();
        assert_eq!(
            completed_after.session_id,
            "00000000-0000-4000-8000-000000000002"
        );
        assert_eq!(
            completed_after.pr_urls,
            vec![
                "https://github.com/themouette/vignoble/pull/201".to_string(),
                "https://github.com/themouette/vignoble/pull/202".to_string(),
            ]
        );
        for idx in 0..4 {
            let term_id = format!("20261201-0003-term{}", idx);
            let reloaded_term = store.read_receipt(&term_id).unwrap();
            assert_eq!(reloaded_term.session_id, format!("initial-session-{}", idx));
            assert!(reloaded_term.pr_urls.is_empty());
        }

        // 4. A running receipt that crashes between polls still extracts session_id and pr_urls.
        let crash_run_id = "20261201-0004-crash";
        let crash_receipt = RunReceipt {
            task_id: "20261201-0004-task".to_string(),
            base: Some("main".to_string()),
            prompt_file: store.prompt_path(crash_run_id),
            log_path: store.log_path(crash_run_id),
            session_path: store.session_path(crash_run_id),
            session_id: "pre-crash-id".to_string(),
            pid: None,
            started_at: "2026-12-01T00:03:00Z".to_string(),
            ..RunReceipt::sample_for_test(crash_run_id, "syrah", "feat/crash", RunStatus::Running)
        };
        fs::write(
            &crash_receipt.session_path,
            concat!(
                r#"{"type":"thread.started","thread_id":"019c7777-0000-7000-8000-000000000777"}"#,
                "\n",
                r#"{"type":"item.completed","item":{"id":"item_7","type":"agent_message","text":"Opened https://github.com/themouette/vignoble/pulls/303"}}"#,
                "\n",
            ),
        )
        .unwrap();
        store.write_receipt(&crash_receipt).unwrap();

        let reconciled_crash = reconcile_running_receipts_with_inline(&ctx, true).unwrap();
        assert_eq!(reconciled_crash, 1);
        let crashed_after = store.read_receipt(crash_run_id).unwrap();
        assert_eq!(crashed_after.status, RunStatus::Crashed);
        assert_eq!(
            crashed_after.session_id,
            "019c7777-0000-7000-8000-000000000777"
        );
        assert_eq!(
            crashed_after.pr_urls,
            vec!["https://github.com/themouette/vignoble/pull/303".to_string()]
        );

        // 5. A dirty receipt that transitions to completed without an on_completed hook syncs pr_urls once.
        let mut ctx_no_hook = ExecutionContext {
            git: ctx.git.clone(),
            main_repo_root: ctx.main_repo_root.clone(),
            repo_name: ctx.repo_name.clone(),
            store: store.clone(),
            config: ctx.config.clone(),
        };
        ctx_no_hook.config.hooks.on_completed = None;

        let main_sha = ctx_no_hook.git.git(&["rev-parse", "main"]).unwrap();
        let exec_sha = ctx_no_hook.git.git(&["rev-parse", "feat/exec"]).unwrap();
        assert_ne!(main_sha, exec_sha);
        run_git(&["branch", "feat/dirty-reconcile", "feat/exec"]);

        let dirty_run_id = "20261201-0005-dirty";
        let dirty_receipt = RunReceipt {
            task_id: "20261201-0005-task".to_string(),
            base: Some("main".to_string()),
            start_sha: main_sha,
            end_sha: None,
            prompt_file: store.prompt_path(dirty_run_id),
            log_path: store.log_path(dirty_run_id),
            session_path: store.session_path(dirty_run_id),
            session_id: "dirty-session-id".to_string(),
            started_at: "2026-12-01T00:04:00Z".to_string(),
            finished_at: Some("2026-12-01T00:04:05Z".to_string()),
            ..RunReceipt::sample_for_test(
                dirty_run_id,
                "syrah",
                "feat/dirty-reconcile",
                RunStatus::Dirty,
            )
        };
        fs::write(
            &dirty_receipt.log_path,
            "Manual PR https://github.com/themouette/vignoble/pulls/404\n",
        )
        .unwrap();
        store.write_receipt(&dirty_receipt).unwrap();

        let reconciled_dirty = reconcile_running_receipts_with_inline(&ctx_no_hook, true).unwrap();
        assert_eq!(reconciled_dirty, 1);
        let dirty_after = store.read_receipt(dirty_run_id).unwrap();
        assert_eq!(dirty_after.status, RunStatus::Completed);
        assert_eq!(dirty_after.end_sha.as_deref(), Some(exec_sha.as_str()));
        assert_eq!(
            dirty_after.pr_urls,
            vec!["https://github.com/themouette/vignoble/pull/404".to_string()]
        );
    }

    #[test]
    fn test_copy_or_migrate_session_for_continuation_copies_local_session_file() {
        use crate::store::RunStatus;

        let tmp = tempfile::tempdir().unwrap();
        let expand_ctx = PathExpandContext::for_home(tmp.path());
        let config = EffectiveConfig::default();

        let runs_dir = tmp.path().join(".git/vignoble/runs");
        fs::create_dir_all(&runs_dir).unwrap();
        let parent_session_path = runs_dir.join("20261201-0001-parent.session.jsonl");
        let new_session_path = runs_dir.join("20261201-0002-child.session.jsonl");
        let new_wt_path = tmp.path().join("merlot");

        let parent = RunReceipt {
            profile: "pi".to_string(),
            session_path: parent_session_path.clone(),
            session_id: "00000000-0000-4000-8000-000000000010".to_string(),
            ..RunReceipt::sample_for_test(
                "20261201-0001-parent",
                "syrah",
                "feat/pause",
                RunStatus::Paused,
            )
        };

        // Missing parent session is a clean no-op.
        copy_or_migrate_session_for_continuation_with_context(
            &config,
            &parent,
            &new_session_path,
            &new_wt_path,
            &expand_ctx,
        )
        .unwrap();
        assert!(!new_session_path.exists());

        // Existing local session file is copied to new_session_path without creating .claude/projects.
        let transcript = "{\"type\":\"session\",\"id\":\"00000000-0000-4000-8000-000000000010\"}\n";
        fs::write(&parent_session_path, transcript).unwrap();

        copy_or_migrate_session_for_continuation_with_context(
            &config,
            &parent,
            &new_session_path,
            &new_wt_path,
            &expand_ctx,
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&new_session_path).unwrap(), transcript);
        assert!(!tmp.path().join(".claude/projects").exists());

        // Same source and destination path preserves all JSONL lines when worktree is unchanged
        // and rewrites old worktree paths in place when migrating to a new cep.
        let syrah_wt_path = tmp.path().join("syrah");
        fs::create_dir_all(&syrah_wt_path).unwrap();
        fs::create_dir_all(&new_wt_path).unwrap();
        let multi_line_transcript = format!(
            concat!(
                "{{\"type\":\"session\",\"id\":\"00000000-0000-4000-8000-000000000010\",\"cwd\":\"{syrah}\"}}\n",
                "{{\"type\":\"message\",\"message\":{{\"role\":\"user\",\"content\":\"Inspect {syrah}/src/lib.rs\"}}}}\n",
            ),
            syrah = syrah_wt_path.display()
        );
        fs::write(&parent_session_path, &multi_line_transcript).unwrap();

        copy_or_migrate_session_for_continuation_with_context(
            &config,
            &parent,
            &parent_session_path,
            &syrah_wt_path,
            &expand_ctx,
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(&parent_session_path).unwrap(),
            multi_line_transcript
        );

        copy_or_migrate_session_for_continuation_with_context(
            &config,
            &parent,
            &parent_session_path,
            &new_wt_path,
            &expand_ctx,
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(&parent_session_path).unwrap(),
            format!(
                concat!(
                    "{{\"type\":\"session\",\"id\":\"00000000-0000-4000-8000-000000000010\",\"cwd\":\"{merlot}\"}}\n",
                    "{{\"type\":\"message\",\"message\":{{\"role\":\"user\",\"content\":\"Inspect {merlot}/src/lib.rs\"}}}}\n",
                ),
                merlot = new_wt_path.display()
            )
        );
    }

    #[test]
    fn test_copy_or_migrate_session_for_continuation_migrates_claude_project_slug_across_ceps() {
        use crate::store::RunStatus;

        let tmp = tempfile::tempdir().unwrap();
        let expand_ctx = PathExpandContext::for_home(tmp.path());
        let config = EffectiveConfig::default();

        let runs_dir = tmp.path().join(".git/vignoble/runs");
        fs::create_dir_all(&runs_dir).unwrap();
        let chardonnay_wt = tmp.path().join("worktrees/chardonnay");
        let syrah_wt = tmp.path().join("worktrees/syrah");
        fs::create_dir_all(&chardonnay_wt).unwrap();
        fs::create_dir_all(&syrah_wt).unwrap();

        let chardonnay_slug = encode_claude_project_slug(&chardonnay_wt);
        let syrah_slug = encode_claude_project_slug(&syrah_wt);
        assert!(chardonnay_slug.ends_with("-worktrees-chardonnay"));
        assert!(syrah_slug.ends_with("-worktrees-syrah"));

        let session_id = "00000000-0000-4000-8000-000000000111";
        let projects_dir = tmp.path().join(".claude/projects");
        let chardonnay_session = projects_dir
            .join(&chardonnay_slug)
            .join(format!("{}.jsonl", session_id));
        let syrah_session = projects_dir
            .join(&syrah_slug)
            .join(format!("{}.jsonl", session_id));

        // 1. Run 1 starts on `chardonnay` and writes Turn 1 to Claude's project slug directory.
        let turn1 = concat!(
            r#"{"type":"user","message":{"role":"user","content":"Turn 1 on chardonnay"}}"#,
            "\n",
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Completed Turn 1."}]}}"#,
            "\n",
        );
        fs::create_dir_all(chardonnay_session.parent().unwrap()).unwrap();
        fs::write(&chardonnay_session, turn1).unwrap();

        let run1 = RunReceipt {
            profile: "claude".to_string(),
            session_path: runs_dir.join("20261201-0001-run1.session.jsonl"),
            session_id: session_id.to_string(),
            ..RunReceipt::sample_for_test(
                "20261201-0001-run1",
                "chardonnay",
                "feat/claude-migrate",
                RunStatus::Paused,
            )
        };
        assert_eq!(
            resolve_session_jsonl_path_with_context(&config, &run1, &expand_ctx),
            Some(chardonnay_session.clone())
        );

        // 2. Hop 1 (`chardonnay -> syrah`): migrate session to `syrah` and `run2.session_path`.
        let run2 = RunReceipt {
            profile: "claude".to_string(),
            session_path: runs_dir.join("20261201-0002-run2.session.jsonl"),
            session_id: session_id.to_string(),
            continue_from: Some(run1.run_id.clone()),
            ..RunReceipt::sample_for_test(
                "20261201-0002-run2",
                "syrah",
                "feat/claude-migrate",
                RunStatus::Running,
            )
        };
        copy_or_migrate_session_for_continuation_with_context(
            &config,
            &run1,
            &run2.session_path,
            &syrah_wt,
            &expand_ctx,
        )
        .unwrap();

        assert_eq!(fs::read_to_string(&run2.session_path).unwrap(), turn1);
        assert_eq!(fs::read_to_string(&syrah_session).unwrap(), turn1);
        assert_eq!(
            resolve_session_jsonl_path_with_context(&config, &run2, &expand_ctx),
            Some(syrah_session.clone())
        );

        // Append Turn 2 in `syrah` and verify `resolve_session_jsonl_path_with_context`
        // resolves `syrah_session` rather than `run2.session_path` or `chardonnay_session`.
        let turn1_and_2 = format!(
            "{}{}\n{}\n",
            turn1,
            r#"{"type":"user","message":{"role":"user","content":"Turn 2 on syrah"}}"#,
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Completed Turn 2."}]}}"#,
        );
        fs::write(&syrah_session, &turn1_and_2).unwrap();
        assert_eq!(
            resolve_session_jsonl_path_with_context(&config, &run2, &expand_ctx),
            Some(syrah_session.clone())
        );

        // 3. Hop 2 (`syrah -> chardonnay`): migrate back to `chardonnay` and verify stale
        // `chardonnay_session` is overwritten with Turn 1 + Turn 2.
        let run3 = RunReceipt {
            profile: "claude".to_string(),
            session_path: runs_dir.join("20261201-0003-run3.session.jsonl"),
            session_id: session_id.to_string(),
            continue_from: Some(run2.run_id.clone()),
            ..RunReceipt::sample_for_test(
                "20261201-0003-run3",
                "chardonnay",
                "feat/claude-migrate",
                RunStatus::Running,
            )
        };
        copy_or_migrate_session_for_continuation_with_context(
            &config,
            &run2,
            &run3.session_path,
            &chardonnay_wt,
            &expand_ctx,
        )
        .unwrap();

        assert_eq!(
            fs::read_to_string(&chardonnay_session).unwrap(),
            turn1_and_2
        );
        assert_eq!(fs::read_to_string(&run3.session_path).unwrap(), turn1_and_2);
        assert_eq!(
            resolve_session_jsonl_path_with_context(&config, &run3, &expand_ctx),
            Some(chardonnay_session.clone())
        );

        // 4. Unsafe session_id is rejected before constructing `<slug>/<session_id>.jsonl`.
        let mut unsafe_parent = run3.clone();
        unsafe_parent.session_id = "../escaped".to_string();
        let unsafe_new_session = runs_dir.join("20261201-0004-unsafe.session.jsonl");
        copy_or_migrate_session_for_continuation_with_context(
            &config,
            &unsafe_parent,
            &unsafe_new_session,
            &syrah_wt,
            &expand_ctx,
        )
        .unwrap();
        assert!(!projects_dir.join("escaped.jsonl").exists());
    }

    #[test]
    fn test_copy_or_migrate_session_rewrites_worktree_paths_and_copies_companion_dir() {
        use crate::store::RunStatus;

        let tmp = tempfile::tempdir().unwrap();
        let expand_ctx = PathExpandContext::for_home(tmp.path());
        let config = EffectiveConfig::default();

        let runs_dir = tmp.path().join(".git/vignoble/runs");
        fs::create_dir_all(&runs_dir).unwrap();
        let chardonnay_wt = tmp.path().join("worktrees/chardonnay");
        let syrah_wt = tmp.path().join("worktrees/syrah");
        fs::create_dir_all(&chardonnay_wt).unwrap();
        fs::create_dir_all(&syrah_wt).unwrap();

        let chardonnay_slug = encode_claude_project_slug(&chardonnay_wt);
        let syrah_slug = encode_claude_project_slug(&syrah_wt);
        let session_id = "00000000-0000-4000-8000-000000000222";
        let projects_dir = tmp.path().join(".claude/projects");
        let chardonnay_dir = projects_dir.join(&chardonnay_slug);
        let chardonnay_session = chardonnay_dir.join(format!("{}.jsonl", session_id));
        let chardonnay_companion = chardonnay_dir.join(session_id);

        let old_wt_str = chardonnay_wt.to_string_lossy();
        let new_wt_str = syrah_wt.to_string_lossy();
        let transcript = format!(
            "{{\"type\":\"user\",\"cwd\":\"{old}\",\"message\":{{\"role\":\"user\",\"content\":\"Edit {old}/src/lib.rs without touching {old}-extra\"}}}}\n",
            old = old_wt_str
        );
        fs::create_dir_all(chardonnay_companion.join("subagents")).unwrap();
        fs::create_dir_all(chardonnay_companion.join("tool-results")).unwrap();
        fs::write(&chardonnay_session, &transcript).unwrap();
        fs::write(
            chardonnay_companion.join("subagents/agent-1.jsonl"),
            format!("{{\"cwd\":\"{}/src\"}}\n", old_wt_str),
        )
        .unwrap();
        fs::write(
            chardonnay_companion.join("tool-results/out.txt"),
            "tool output\n",
        )
        .unwrap();

        let parent = RunReceipt {
            profile: "claude".to_string(),
            session_path: runs_dir.join("20261201-0010-run1.session.jsonl"),
            session_id: session_id.to_string(),
            ..RunReceipt::sample_for_test(
                "20261201-0010-run1",
                "chardonnay",
                "feat/rewrite",
                RunStatus::Paused,
            )
        };

        // Same-worktree migration leaves transcript paths unchanged.
        let same_wt_session = runs_dir.join("20261201-0011-same.session.jsonl");
        copy_or_migrate_session_for_continuation_with_context(
            &config,
            &parent,
            &same_wt_session,
            &chardonnay_wt,
            &expand_ctx,
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&same_wt_session).unwrap(), transcript);

        // Cross-worktree migration rewrites old worktree paths and copies companion files.
        let child_session = runs_dir.join("20261201-0012-child.session.jsonl");
        copy_or_migrate_session_for_continuation_with_context(
            &config,
            &parent,
            &child_session,
            &syrah_wt,
            &expand_ctx,
        )
        .unwrap();

        let expected_transcript = format!(
            "{{\"type\":\"user\",\"cwd\":\"{new_wt}\",\"message\":{{\"role\":\"user\",\"content\":\"Edit {new_wt}/src/lib.rs without touching {old_wt}-extra\"}}}}\n",
            new_wt = new_wt_str,
            old_wt = old_wt_str
        );
        assert_eq!(
            fs::read_to_string(&child_session).unwrap(),
            expected_transcript
        );

        let syrah_dir = projects_dir.join(&syrah_slug);
        assert_eq!(
            fs::read_to_string(syrah_dir.join(format!("{}.jsonl", session_id))).unwrap(),
            expected_transcript
        );
        assert_eq!(
            fs::read_to_string(syrah_dir.join(session_id).join("subagents/agent-1.jsonl")).unwrap(),
            format!("{{\"cwd\":\"{}/src\"}}\n", new_wt_str)
        );
        assert_eq!(
            fs::read_to_string(syrah_dir.join(session_id).join("tool-results/out.txt")).unwrap(),
            "tool output\n"
        );

        // Migration from `main` checkout to a linked `cep` rewrites repo root and preserves subdirectory suffixes.
        let main_root = tmp.path().to_path_buf();
        let main_root_str = main_root.to_string_lossy();
        let main_session_src = runs_dir.join("20261201-0020-main.session.jsonl");
        let main_transcript = format!(
            "{{\"type\":\"session\",\"cwd\":\"{main}\"}}\n{{\"type\":\"tool\",\"cwd\":\"{main}/crates/saisonnier\",\"path\":\"{main}/crates/saisonnier/src/lib.rs\"}}\n",
            main = main_root_str
        );
        fs::write(&main_session_src, &main_transcript).unwrap();
        let main_parent = RunReceipt {
            profile: "pi".to_string(),
            session_path: main_session_src,
            session_id: "00000000-0000-4000-8000-000000000223".to_string(),
            ..RunReceipt::sample_for_test(
                "20261201-0020-main",
                "main",
                "feat/from-main",
                RunStatus::Paused,
            )
        };
        let from_main_child = runs_dir.join("20261201-0021-from-main.session.jsonl");
        let main_pi_companion =
            runs_dir.join("20261201-0020-main.session/sub-worker/run-0/session.jsonl");
        fs::create_dir_all(main_pi_companion.parent().unwrap()).unwrap();
        fs::write(
            &main_pi_companion,
            format!(
                "{{\"type\":\"message\",\"cwd\":\"{main}\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"toolCall\",\"name\":\"read\",\"arguments\":{{\"path\":\"{main}/crates/saisonnier/src/lib.rs\"}}}}]}}}}\n",
                main = main_root_str
            ),
        )
        .unwrap();
        copy_or_migrate_session_for_continuation_with_context(
            &config,
            &main_parent,
            &from_main_child,
            &syrah_wt,
            &expand_ctx,
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(&from_main_child).unwrap(),
            format!(
                "{{\"type\":\"session\",\"cwd\":\"{syrah}\"}}\n{{\"type\":\"tool\",\"cwd\":\"{syrah}/crates/saisonnier\",\"path\":\"{syrah}/crates/saisonnier/src/lib.rs\"}}\n",
                syrah = new_wt_str
            )
        );
        let copied_pi_companion =
            runs_dir.join("20261201-0021-from-main.session/sub-worker/run-0/session.jsonl");
        assert_eq!(
            fs::read_to_string(&copied_pi_companion).unwrap(),
            format!(
                "{{\"type\":\"message\",\"cwd\":\"{syrah}\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"toolCall\",\"name\":\"read\",\"arguments\":{{\"path\":\"{syrah}/crates/saisonnier/src/lib.rs\"}}}}]}}}}\n",
                syrah = new_wt_str
            )
        );
    }

    #[test]
    fn test_extract_last_session_model_from_jsonl_ignores_synthetic_and_preserves_aliases() {
        let jsonl = concat!(
            r#"{"type":"assistant","message":{"role":"assistant","model":"claude-sonnet-4-5-20250929","content":[{"type":"text","text":"Turn 1"}]}}"#,
            "\n",
            r#"{"type":"assistant","message":{"role":"assistant","model":"<synthetic>","content":[{"type":"text","text":"Model set to opus"}]}}"#,
            "\n",
            r#"{"type":"assistant","message":{"role":"assistant","model":"claude-opus-4-6","content":[{"type":"text","text":"Turn 2"}]}}"#,
            "\n",
            r#"{"type":"assistant","message":{"role":"assistant","model":"<synthetic>","content":[{"type":"text","text":"Done"}]}}"#,
            "\n",
        );

        // Mid-session model switch from sonnet to opus updates the model.
        assert_eq!(
            extract_last_session_model_from_jsonl(jsonl, Some("sonnet")).as_deref(),
            Some("claude-opus-4-6")
        );
        assert_eq!(
            extract_last_session_model_from_jsonl(jsonl, Some("sonnet:high")).as_deref(),
            Some("claude-opus-4-6")
        );
        assert_eq!(
            extract_last_session_model_from_jsonl(jsonl, None).as_deref(),
            Some("claude-opus-4-6")
        );

        // Matching base alias or thinking suffix is preserved.
        assert_eq!(
            extract_last_session_model_from_jsonl(jsonl, Some("opus")).as_deref(),
            Some("opus")
        );
        assert_eq!(
            extract_last_session_model_from_jsonl(jsonl, Some("opus:high")).as_deref(),
            Some("opus:high")
        );
        assert_eq!(
            extract_last_session_model_from_jsonl(jsonl, Some("claude-opus-4-6:high")).as_deref(),
            Some("claude-opus-4-6:high")
        );

        let dated_sonnet = r#"{"type":"assistant","message":{"role":"assistant","model":"claude-sonnet-4-5-20250929","content":[]}}"#;
        assert_eq!(
            extract_last_session_model_from_jsonl(dated_sonnet, Some("claude-sonnet-4-5:high"))
                .as_deref(),
            Some("claude-sonnet-4-5:high")
        );
        assert_eq!(
            extract_last_session_model_from_jsonl(dated_sonnet, Some("sonnet:high")).as_deref(),
            Some("sonnet:high")
        );

        // Empty or synthetic-only transcript falls back to recorded model.
        let synthetic_only =
            r#"{"type":"assistant","message":{"role":"assistant","model":"<synthetic>"}}"#;
        assert_eq!(
            extract_last_session_model_from_jsonl(synthetic_only, Some("haiku")).as_deref(),
            Some("haiku")
        );
        assert_eq!(
            extract_last_session_model_from_jsonl(synthetic_only, None),
            None
        );
    }
}
