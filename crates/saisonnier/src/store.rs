use anyhow::{bail, Context, Result};
use cli_core::ui::{
    unix_secs_to_ymdhms, AGENT_WAITING_SYMBOL, AGENT_WARNING_SYMBOL, AGENT_WORKING_SYMBOL,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read};
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex,
};
use std::time::{SystemTime, UNIX_EPOCH};

pub const SCHEMA_VERSION: u32 = 1;

static ID_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct Labels(pub BTreeMap<String, Vec<String>>);

impl Labels {
    pub fn new() -> Self {
        Self(BTreeMap::new())
    }

    pub fn values_of(&self, key: &str) -> Option<&[String]> {
        self.0.get(key).map(Vec::as_slice)
    }

    pub fn merge_from(&mut self, other: &Labels) {
        for (k, vals) in &other.0 {
            if vals.is_empty() {
                continue;
            }
            let entry = self.0.entry(k.clone()).or_default();
            for v in vals {
                if !v.is_empty() && !entry.iter().any(|existing| existing == v) {
                    entry.push(v.clone());
                }
            }
        }
    }
}

impl Deref for Labels {
    type Target = BTreeMap<String, Vec<String>>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for Labels {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl From<BTreeMap<String, Vec<String>>> for Labels {
    fn from(map: BTreeMap<String, Vec<String>>) -> Self {
        Self(map)
    }
}

impl<'a> IntoIterator for &'a Labels {
    type Item = (&'a String, &'a Vec<String>);
    type IntoIter = std::collections::btree_map::Iter<'a, String, Vec<String>>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl IntoIterator for Labels {
    type Item = (String, Vec<String>);
    type IntoIter = std::collections::btree_map::IntoIter<String, Vec<String>>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawLabelMapValue {
    Many(Vec<String>),
    Single(String),
}

impl<'de> Deserialize<'de> for Labels {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw_map = BTreeMap::<String, RawLabelMapValue>::deserialize(deserializer)?;
        let mut labels = Labels::new();
        for (raw_k, raw_v) in raw_map {
            let k = raw_k.trim();
            validate_label_key(k, &raw_k).map_err(serde::de::Error::custom)?;
            match raw_v {
                RawLabelMapValue::Many(items) => {
                    let mut values = Vec::new();
                    for item in items {
                        let v = item.trim();
                        let spec = format!("{}:{}", k, v);
                        validate_label_value(v, &spec).map_err(serde::de::Error::custom)?;
                        if !values.iter().any(|existing| existing == v) {
                            values.push(v.to_string());
                        }
                    }
                    if !values.is_empty() {
                        labels.0.insert(k.to_string(), values);
                    }
                }
                RawLabelMapValue::Single(s) => {
                    let trimmed = s.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let full_spec = format!("{}:{}", k, trimmed);
                    let mut values = Vec::new();
                    for part in trimmed.split(',') {
                        let v = part.trim();
                        validate_label_value(v, &full_spec).map_err(serde::de::Error::custom)?;
                        if !values.iter().any(|existing| existing == v) {
                            values.push(v.to_string());
                        }
                    }
                    if !values.is_empty() {
                        labels.0.insert(k.to_string(), values);
                    }
                }
            }
        }
        Ok(labels)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QueuedTask {
    pub schema_version: u32,
    pub task_id: String,
    pub created_at: String,
    #[serde(default)]
    pub title: Option<String>,
    pub prompt: String,
    pub branch: Option<String>,
    pub base: Option<String>,
    pub profile: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub continue_from: Option<String>,
    #[serde(default)]
    pub labels: Labels,
    #[serde(default)]
    pub hold: bool,
    #[serde(default)]
    pub interactive: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused_stash_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused_from_run: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

#[cfg(test)]
impl QueuedTask {
    pub fn sample_for_test(task_id: &str, prompt: &str) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            task_id: task_id.to_string(),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            title: None,
            prompt: prompt.to_string(),
            branch: None,
            base: None,
            profile: None,
            model: None,
            continue_from: None,
            labels: Labels::default(),
            hold: false,
            interactive: false,
            paused_stash_sha: None,
            paused_from_run: None,
            last_error: None,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Running,
    Paused,
    Completed,
    NoChanges,
    Dirty,
    Failed,
    Crashed,
    Cancelled,
}

impl RunStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Completed => "completed",
            Self::NoChanges => "no_changes",
            Self::Dirty => "dirty",
            Self::Failed => "failed",
            Self::Crashed => "crashed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn badge(self) -> &'static str {
        match self {
            Self::Running => AGENT_WORKING_SYMBOL,
            Self::Paused => "⏸",
            Self::Completed => "✔",
            Self::NoChanges => AGENT_WAITING_SYMBOL,
            Self::Dirty | Self::Crashed => AGENT_WARNING_SYMBOL,
            Self::Failed | Self::Cancelled => "✖",
        }
    }

    pub fn color(self) -> &'static str {
        match self {
            Self::Running => "cyan",
            Self::Completed => "green",
            Self::NoChanges | Self::Paused => "yellow",
            Self::Dirty | Self::Crashed => "orange",
            Self::Failed | Self::Cancelled => "red",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TurnKind {
    Run,
    Interactive,
    Send,
    Resume,
}

impl TurnKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Run => "run",
            Self::Interactive => "interactive",
            Self::Send => "send",
            Self::Resume => "resume",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunTurn {
    pub turn_id: String,
    pub task_id: String,
    pub kind: TurnKind,
    pub cep: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parcelle: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_key: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    pub prompt_file: PathBuf,
    pub log_path: PathBuf,
    pub start_sha: String,
    pub end_sha: Option<String>,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub exit_code: Option<i32>,
    pub status: RunStatus,
    pub summary: Option<String>,
}

impl RunTurn {
    pub fn elapsed_secs(&self, now_unix_secs: u64) -> Option<u64> {
        let start_secs = parse_iso8601_utc_secs(&self.started_at)?;
        let end_secs = self.finished_at.as_deref().and_then(parse_iso8601_utc_secs);
        match end_secs {
            Some(end) => Some(end.saturating_sub(start_secs)),
            None if self.status == RunStatus::Running => {
                Some(now_unix_secs.saturating_sub(start_secs))
            }
            None => None,
        }
    }

    pub fn duration_label(&self, now_unix_secs: u64) -> String {
        self.elapsed_secs(now_unix_secs)
            .map(format_duration)
            .unwrap_or_else(|| "-".to_string())
    }
}

pub(crate) fn sanitize_dispatch_value(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
}

fn sanitize_turn_env_value(raw: Option<&str>) -> Option<String> {
    sanitize_dispatch_value(raw).map(str::to_string)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnLocation {
    pub parcelle: Option<String>,
    pub host_key: Option<String>,
    pub repo_key: Option<String>,
}

impl TurnLocation {
    pub fn from_env_and_repo_with(
        parcelle_env: Option<&str>,
        host_key_env: Option<&str>,
        fallback_parcelle: Option<&str>,
        git: &git_core::GitRunner,
        repo_root: &Path,
    ) -> Self {
        let parcelle = sanitize_turn_env_value(parcelle_env)
            .or_else(|| sanitize_turn_env_value(fallback_parcelle));
        let host_key = sanitize_turn_env_value(host_key_env)
            .or_else(|| Some(cli_core::parcelle::LOCAL_HOST_KEY.to_string()));
        let repo_key =
            Some(cli_core::repo_url::resolve_origin_repo_key(git, repo_root).to_string());
        Self {
            parcelle,
            host_key,
            repo_key,
        }
    }

    pub fn from_context(ctx: &crate::commands::ExecutionContext) -> Self {
        let parcelle_env = std::env::var("VIGNOBLE_PARCELLE").ok();
        let host_key_env = std::env::var("VIGNOBLE_HOST_KEY").ok();
        Self::from_env_and_repo_with(
            parcelle_env.as_deref(),
            host_key_env.as_deref(),
            ctx.config.active_parcelle.as_deref(),
            &ctx.git,
            &ctx.main_repo_root,
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunReceipt {
    pub schema_version: u32,
    pub run_id: String,
    pub task_id: String,
    #[serde(default)]
    pub title: Option<String>,
    pub cep: String,
    pub branch: String,
    pub base: Option<String>,
    pub start_sha: String,
    pub end_sha: Option<String>,
    pub profile: String,
    #[serde(default)]
    pub model: Option<String>,
    pub prompt_file: PathBuf,
    pub log_path: PathBuf,
    pub session_path: PathBuf,
    pub session_id: String,
    pub tmux_session: String,
    #[serde(default)]
    pub pid: Option<u32>,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub exit_code: Option<i32>,
    pub status: RunStatus,
    pub summary: Option<String>,
    #[serde(default)]
    pub seen: bool,
    #[serde(default)]
    pub labels: Labels,
    #[serde(default)]
    pub interactive: bool,
    #[serde(default)]
    pub continue_from: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pr_urls: Vec<String>,
    #[serde(default)]
    pub pause_requested: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused_stash_sha: Option<String>,
    #[serde(default)]
    pub turns: Vec<RunTurn>,
}

impl RunReceipt {
    fn synthesized_initial_turn(&self) -> RunTurn {
        RunTurn {
            turn_id: self.run_id.clone(),
            task_id: self.task_id.clone(),
            kind: if self.interactive {
                TurnKind::Interactive
            } else {
                TurnKind::Run
            },
            cep: self.cep.clone(),
            parcelle: None,
            host_key: None,
            repo_key: None,
            model: self.model.clone(),
            prompt_file: self.prompt_file.clone(),
            log_path: self.log_path.clone(),
            start_sha: self.start_sha.clone(),
            end_sha: self.end_sha.clone(),
            started_at: self.started_at.clone(),
            finished_at: self.finished_at.clone(),
            exit_code: self.exit_code,
            status: self.status,
            summary: self.summary.clone(),
        }
    }

    pub fn effective_turns(&self) -> Vec<RunTurn> {
        if !self.turns.is_empty() {
            self.turns.clone()
        } else {
            vec![self.synthesized_initial_turn()]
        }
    }

    pub fn ensure_initial_turn_recorded(&mut self) {
        if self.turns.is_empty() {
            self.turns.push(self.synthesized_initial_turn());
        }
    }

    pub fn active_turn_mut(&mut self) -> Option<&mut RunTurn> {
        self.turns.last_mut()
    }

    pub fn classify_completion_status(
        start_sha: &str,
        end_sha: Option<&str>,
        exit_code: i32,
        dirty: bool,
    ) -> RunStatus {
        if exit_code == 0 && !dirty {
            if end_sha == Some(start_sha) {
                RunStatus::NoChanges
            } else {
                RunStatus::Completed
            }
        } else if exit_code == 0 {
            RunStatus::Dirty
        } else {
            RunStatus::Failed
        }
    }

    pub fn finalize_active_turn(
        &mut self,
        status: RunStatus,
        end_sha: Option<String>,
        finished_at: Option<String>,
        exit_code: Option<i32>,
        summary: Option<String>,
    ) {
        if let Some(turn) = self.active_turn_mut() {
            turn.status = status;
            if end_sha.is_some() {
                turn.end_sha = end_sha;
            }
            if finished_at.is_some() {
                turn.finished_at = finished_at;
            }
            if exit_code.is_some() {
                turn.exit_code = exit_code;
            }
            if summary.is_some() {
                turn.summary = summary;
            }
        }
    }

    pub fn elapsed_secs(&self, now_unix_secs: u64) -> Option<u64> {
        let start_secs = parse_iso8601_utc_secs(&self.started_at)?;
        let end_secs = self.finished_at.as_deref().and_then(parse_iso8601_utc_secs);
        match end_secs {
            Some(end) => Some(end.saturating_sub(start_secs)),
            None if self.status == RunStatus::Running => {
                Some(now_unix_secs.saturating_sub(start_secs))
            }
            None => None,
        }
    }

    pub fn duration_label(&self, now_unix_secs: u64) -> String {
        self.elapsed_secs(now_unix_secs)
            .map(format_duration)
            .unwrap_or_else(|| "-".to_string())
    }

    /// Resolve the run title or the first non-empty line of `prompt_file`, sanitized and middle-truncated to `max_width`.
    pub fn display_title_or_prompt_preview(&self, max_width: usize) -> Option<String> {
        const MAX_PROMPT_PREVIEW_BYTES: u64 = 64 * 1024;

        if let Some(ref title) = self.title {
            let sanitized = cli_core::ui::sanitize_single_line_preview(title);
            if !sanitized.is_empty() {
                return Some(cli_core::ui::middle_ellipsis_preview(&sanitized, max_width));
            }
        }

        let file = File::open(&self.prompt_file).ok()?;
        let mut reader = BufReader::new(file.take(MAX_PROMPT_PREVIEW_BYTES));
        let mut line = String::new();
        loop {
            line.clear();
            let bytes_read = reader.read_line(&mut line).ok()?;
            if bytes_read == 0 {
                return None;
            }
            let sanitized = cli_core::ui::sanitize_single_line_preview(&line);
            if !sanitized.is_empty() {
                return Some(cli_core::ui::middle_ellipsis_preview(&sanitized, max_width));
            }
        }
    }

    #[cfg(test)]
    pub fn sample_for_test(run_id: &str, cep: &str, branch: &str, status: RunStatus) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            run_id: run_id.to_string(),
            task_id: format!("{}-task", run_id),
            title: None,
            cep: cep.to_string(),
            branch: branch.to_string(),
            base: Some("origin/main".to_string()),
            start_sha: "1111111111111111111111111111111111111111".to_string(),
            end_sha: None,
            profile: "pi".to_string(),
            model: None,
            prompt_file: PathBuf::from("/tmp/prompt.md"),
            log_path: PathBuf::from("/tmp/run.log"),
            session_path: PathBuf::from("/tmp/session.jsonl"),
            session_id: "00000000-0000-4000-8000-000000000001".to_string(),
            tmux_session: String::new(),
            pid: None,
            started_at: "2026-01-01T00:00:00Z".to_string(),
            finished_at: None,
            exit_code: None,
            status,
            summary: None,
            seen: false,
            labels: Labels::default(),
            interactive: false,
            continue_from: None,
            pr_urls: Vec::new(),
            pause_requested: false,
            paused_stash_sha: None,
            turns: Vec::new(),
        }
    }
}

pub fn short_sha(sha: &str) -> &str {
    short_sha_len(sha, 7)
}

pub fn short_sha_len(sha: &str, max_len: usize) -> &str {
    match sha.char_indices().nth(max_len) {
        Some((idx, _)) => &sha[..idx],
        None => sha,
    }
}

pub fn first_line_preview(text: &str, max_chars: usize) -> String {
    let first_line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let mut out: String = first_line.chars().take(max_chars).collect();
    if first_line.chars().count() > max_chars {
        out.push_str("...");
    }
    out
}

pub fn normalize_title(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LabelOp {
    Set { key: String, values: Vec<String> },
    RemoveKey { key: String },
    RemoveKeyValue { key: String, values: Vec<String> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LabelFilter {
    IncludeKey { key: String },
    IncludeKeyValue { key: String, values: Vec<String> },
    ExcludeKey { key: String },
    ExcludeKeyValue { key: String, values: Vec<String> },
}

impl LabelFilter {
    pub fn matches(&self, labels: &Labels) -> bool {
        match self {
            Self::IncludeKey { key } => labels.get(key).is_some_and(|vals| !vals.is_empty()),
            Self::IncludeKeyValue { key, values } => labels.get(key).is_some_and(|existing| {
                values.iter().any(|want| existing.iter().any(|v| v == want))
            }),
            Self::ExcludeKey { key } => !labels.get(key).is_some_and(|vals| !vals.is_empty()),
            Self::ExcludeKeyValue { key, values } => !labels.get(key).is_some_and(|existing| {
                values.iter().any(|want| existing.iter().any(|v| v == want))
            }),
        }
    }
}

pub fn validate_label_key(key: &str, raw_spec: &str) -> Result<()> {
    if key.is_empty() {
        bail!(
            "Invalid label spec '{}': label key cannot be empty",
            raw_spec
        );
    }
    if key.starts_with('+') || key.starts_with('-') {
        bail!(
            "Invalid label spec '{}': label key '{}' cannot start with '+' or '-'",
            raw_spec,
            key
        );
    }
    if key
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || c == ':' || c == '=' || c == ',')
    {
        bail!(
            "Invalid label spec '{}': label key '{}' cannot contain whitespace, ':', '=', or ','",
            raw_spec,
            key
        );
    }
    Ok(())
}

pub fn validate_label_value(value: &str, raw_spec: &str) -> Result<()> {
    if value.is_empty() {
        bail!(
            "Invalid label spec '{}': label value cannot be empty",
            raw_spec
        );
    }
    if value
        .chars()
        .any(|c| c == ',' || c.is_whitespace() || c.is_control())
    {
        bail!(
            "Invalid label spec '{}': label value '{}' cannot contain whitespace, ',', or control characters",
            raw_spec,
            value
        );
    }
    Ok(())
}

fn parse_comma_separated_values(raw_values: &str, raw_spec: &str) -> Result<Vec<String>> {
    if raw_values.is_empty() {
        validate_label_value("", raw_spec)?;
    }
    let mut values = Vec::new();
    for part in raw_values.split(',') {
        let val = part.trim();
        validate_label_value(val, raw_spec)?;
        if !values.iter().any(|existing| existing == val) {
            values.push(val.to_string());
        }
    }
    Ok(values)
}

pub fn parse_label_spec(raw: &str) -> Result<LabelOp> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("Invalid label spec '': label spec cannot be empty");
    }

    let (is_remove, rest) = if let Some(after_minus) = trimmed.strip_prefix('-') {
        (true, after_minus)
    } else if let Some(after_plus) = trimmed.strip_prefix('+') {
        (false, after_plus)
    } else {
        (false, trimmed)
    };

    if let Some(sep_idx) = rest.find([':', '=']) {
        let key = rest[..sep_idx].trim();
        let raw_values = rest[sep_idx + 1..].trim();
        validate_label_key(key, raw)?;
        let values = parse_comma_separated_values(raw_values, raw)?;
        if is_remove {
            Ok(LabelOp::RemoveKeyValue {
                key: key.to_string(),
                values,
            })
        } else {
            Ok(LabelOp::Set {
                key: key.to_string(),
                values,
            })
        }
    } else {
        let key = rest.trim();
        validate_label_key(key, raw)?;
        if is_remove {
            Ok(LabelOp::RemoveKey {
                key: key.to_string(),
            })
        } else {
            bail!(
                "Invalid label spec '{}': expected 'key:value' or 'key=value'",
                raw
            );
        }
    }
}

pub fn apply_label_op(labels: &mut Labels, op: LabelOp) {
    match op {
        LabelOp::Set { key, values } => {
            if values.is_empty() {
                return;
            }
            let entry = labels.0.entry(key).or_default();
            for value in values {
                if !entry.iter().any(|v| v == &value) {
                    entry.push(value);
                }
            }
        }
        LabelOp::RemoveKey { key } => {
            labels.0.remove(&key);
        }
        LabelOp::RemoveKeyValue { key, values } => {
            if let Some(existing) = labels.0.get_mut(&key) {
                existing.retain(|v| !values.iter().any(|rem| rem == v));
                if existing.is_empty() {
                    labels.0.remove(&key);
                }
            }
        }
    }
}

pub fn apply_label_spec(labels: &mut Labels, spec: &str) -> Result<()> {
    let op = parse_label_spec(spec)?;
    apply_label_op(labels, op);
    Ok(())
}

pub fn apply_label_specs<I, S>(labels: &mut Labels, specs: I) -> Result<()>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    for spec in specs {
        apply_label_spec(labels, spec.as_ref())?;
    }
    Ok(())
}

pub fn split_label_spec_list(raw: &str) -> Vec<String> {
    let mut specs: Vec<String> = Vec::new();
    for part in raw.split(',').map(str::trim) {
        if part.is_empty() {
            if let Some(last) = specs.last_mut() {
                last.push(',');
            } else if !raw.trim().is_empty() {
                specs.push(String::new());
            }
            continue;
        }
        let starts_new_spec = part.starts_with('+')
            || part.starts_with('-')
            || part.contains(':')
            || part.contains('=');
        let prev_has_sep = specs
            .last()
            .is_some_and(|prev| prev.contains(':') || prev.contains('='));
        if !starts_new_spec && prev_has_sep {
            if let Some(last) = specs.last_mut() {
                last.push(',');
                last.push_str(part);
            }
        } else {
            specs.push(part.to_string());
        }
    }
    specs
}

pub fn validate_label_map(raw_map: &Labels) -> Result<Labels> {
    let mut validated = Labels::new();
    for (raw_k, raw_vals) in &raw_map.0 {
        let k = raw_k.trim();
        validate_label_key(k, k)?;
        let mut values = Vec::new();
        for raw_v in raw_vals {
            let v = raw_v.trim();
            let spec = format!("{}:{}", k, v);
            validate_label_value(v, &spec)?;
            if !values.iter().any(|existing| existing == v) {
                values.push(v.to_string());
            }
        }
        if !values.is_empty() {
            validated.0.insert(k.to_string(), values);
        }
    }
    Ok(validated)
}

pub fn parse_label_filter(raw: &str) -> Result<LabelFilter> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("Invalid label filter '': filter cannot be empty");
    }

    let (is_exclude, rest) = if let Some(after_minus) = trimmed.strip_prefix('-') {
        (true, after_minus)
    } else if let Some(after_plus) = trimmed.strip_prefix('+') {
        (false, after_plus)
    } else {
        (false, trimmed)
    };

    if let Some(sep_idx) = rest.find([':', '=']) {
        let key = rest[..sep_idx].trim();
        let raw_values = rest[sep_idx + 1..].trim();
        validate_label_key(key, raw)?;
        let values = parse_comma_separated_values(raw_values, raw)?;
        if is_exclude {
            Ok(LabelFilter::ExcludeKeyValue {
                key: key.to_string(),
                values,
            })
        } else {
            Ok(LabelFilter::IncludeKeyValue {
                key: key.to_string(),
                values,
            })
        }
    } else {
        let key = rest.trim();
        validate_label_key(key, raw)?;
        if is_exclude {
            Ok(LabelFilter::ExcludeKey {
                key: key.to_string(),
            })
        } else {
            Ok(LabelFilter::IncludeKey {
                key: key.to_string(),
            })
        }
    }
}

pub fn parse_label_filters<I, S>(specs: I) -> Result<Vec<LabelFilter>>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    specs
        .into_iter()
        .map(|s| parse_label_filter(s.as_ref()))
        .collect()
}

pub fn matches_label_filters(labels: &Labels, filters: &[LabelFilter]) -> bool {
    filters.iter().all(|f| f.matches(labels))
}

pub fn format_labels_display(labels: &Labels) -> String {
    labels
        .iter()
        .flat_map(|(k, vals)| {
            vals.iter()
                .filter(|v| !v.is_empty())
                .map(move |v| format!("{}:{}", k, v))
        })
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn format_labels_env(labels: &Labels) -> String {
    labels
        .iter()
        .flat_map(|(k, vals)| {
            vals.iter()
                .filter(|v| !v.is_empty())
                .map(move |v| format!("{}:{}", k, v))
        })
        .collect::<Vec<_>>()
        .join(",")
}

pub fn compare_label_keys(a: &str, b: &str) -> std::cmp::Ordering {
    match (a == "feature", b == "feature") {
        (true, false) => std::cmp::Ordering::Less,
        (false, true) => std::cmp::Ordering::Greater,
        _ => a.cmp(b),
    }
}

pub fn complete_label_input(catalog: &Labels, raw_input: &str) -> Vec<String> {
    if raw_input
        .chars()
        .any(|c| c.is_whitespace() || c.is_control())
    {
        return Vec::new();
    }

    let (sign, rest) = if let Some(after_plus) = raw_input.strip_prefix('+') {
        ("+", after_plus)
    } else if let Some(after_minus) = raw_input.strip_prefix('-') {
        ("-", after_minus)
    } else {
        ("", raw_input)
    };

    if let Some(sep_idx) = rest.find([':', '=']) {
        let key = &rest[..sep_idx];
        let sep = &rest[sep_idx..=sep_idx];
        let after_sep = &rest[sep_idx + 1..];
        let Some(values) = catalog.values_of(key) else {
            return Vec::new();
        };

        if let Some(last_comma) = after_sep.rfind(',') {
            let before_comma = &after_sep[..last_comma];
            let val_query = &after_sep[last_comma + 1..];
            let prior_values: Vec<&str> = before_comma.split(',').collect();
            if prior_values.iter().any(|p| p.is_empty()) {
                return Vec::new();
            }
            let mut matched: Vec<&str> = values
                .iter()
                .map(String::as_str)
                .filter(|v| !prior_values.contains(v) && v.starts_with(val_query))
                .collect();
            matched.sort_unstable();
            matched.dedup();
            matched
                .into_iter()
                .map(|v| format!("{sign}{key}{sep}{before_comma},{v}"))
                .collect()
        } else {
            let mut matched: Vec<&str> = values
                .iter()
                .map(String::as_str)
                .filter(|v| v.starts_with(after_sep))
                .collect();
            matched.sort_unstable();
            matched.dedup();
            matched
                .into_iter()
                .map(|v| format!("{sign}{key}{sep}{v}"))
                .collect()
        }
    } else {
        if rest.contains(',') || rest.starts_with('+') || rest.starts_with('-') {
            return Vec::new();
        }
        let mut keys: Vec<&str> = catalog
            .0
            .iter()
            .filter(|(k, vals)| !vals.is_empty() && k.starts_with(rest))
            .map(|(k, _)| k.as_str())
            .collect();
        keys.sort_by(|a, b| compare_label_keys(a, b));
        keys.into_iter().map(|k| format!("{sign}{k}:")).collect()
    }
}

#[derive(Debug, Default)]
struct TickLockState {
    file: Option<File>,
    depth: usize,
}

#[derive(Debug)]
pub struct TickLock {
    store: VignobleStore,
}

impl Drop for TickLock {
    fn drop(&mut self) {
        if let Ok(mut state) = self.store.lock_state.lock() {
            state.depth = state.depth.saturating_sub(1);
            if state.depth == 0 {
                if let Some(file) = state.file.take() {
                    let _ = file.unlock();
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct VignobleStore {
    root: PathBuf,
    lock_state: Arc<Mutex<TickLockState>>,
}

impl VignobleStore {
    pub fn from_git_common_dir(git_common_dir: &Path) -> Self {
        Self {
            root: git_common_dir.join("vignoble"),
            lock_state: Arc::new(Mutex::new(TickLockState::default())),
        }
    }

    pub fn queue_dir(&self) -> PathBuf {
        self.root.join("queue")
    }

    pub fn runs_dir(&self) -> PathBuf {
        self.root.join("runs")
    }

    pub fn tick_lock_path(&self) -> PathBuf {
        self.root.join("tick.lock")
    }

    pub fn task_path(&self, task_id: &str) -> PathBuf {
        self.queue_dir().join(format!("{}.json", task_id))
    }

    pub fn receipt_path(&self, run_id: &str) -> PathBuf {
        self.runs_dir().join(format!("{}.json", run_id))
    }

    pub fn prompt_path(&self, run_id: &str) -> PathBuf {
        self.runs_dir().join(format!("{}.prompt.md", run_id))
    }

    pub fn log_path(&self, run_id: &str) -> PathBuf {
        self.runs_dir().join(format!("{}.log", run_id))
    }

    pub fn session_path(&self, run_id: &str) -> PathBuf {
        self.runs_dir().join(format!("{}.session.jsonl", run_id))
    }

    pub fn session_companion_dir(&self, run_id: &str) -> PathBuf {
        self.runs_dir().join(format!("{}.session", run_id))
    }

    pub fn ensure_dirs(&self) -> Result<()> {
        fs::create_dir_all(self.queue_dir())?;
        fs::create_dir_all(self.runs_dir())?;
        Ok(())
    }

    /// Acquire an exclusive advisory lock on `tick.lock`.
    /// The returned `TickLock` holds the lock until dropped.
    pub fn acquire_tick_lock(&self) -> Result<TickLock> {
        fs::create_dir_all(&self.root)?;
        let mut state = self
            .lock_state
            .lock()
            .map_err(|_| anyhow::anyhow!("Failed to lock internal tick lock state"))?;
        if state.depth == 0 {
            let lock_path = self.tick_lock_path();
            let file = OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(&lock_path)
                .with_context(|| format!("Failed to open lock file {}", lock_path.display()))?;
            file.lock()
                .with_context(|| format!("Failed to lock {}", lock_path.display()))?;
            state.file = Some(file);
        }
        state.depth += 1;
        drop(state);
        Ok(TickLock {
            store: self.clone(),
        })
    }

    /// Temporarily release `tick.lock` while invoking a child hook process so nested
    /// `saisonnier` commands (such as `label` or `unhold`) do not deadlock on `tick.lock`.
    pub fn with_tick_lock_released<T, F: FnOnce() -> T>(&self, f: F) -> T {
        let unlocked = {
            let Ok(state) = self.lock_state.lock() else {
                return f();
            };
            if state.depth > 0 {
                if let Some(ref file) = state.file {
                    let _ = file.unlock();
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };

        struct RelockGuard<'a> {
            store: &'a VignobleStore,
            active: bool,
        }

        impl Drop for RelockGuard<'_> {
            fn drop(&mut self) {
                if self.active {
                    if let Ok(state) = self.store.lock_state.lock() {
                        if state.depth > 0 {
                            if let Some(ref file) = state.file {
                                let _ = file.lock();
                            }
                        }
                    }
                }
            }
        }

        let _guard = RelockGuard {
            store: self,
            active: unlocked,
        };
        f()
    }

    pub fn write_task(&self, task: &QueuedTask) -> Result<PathBuf> {
        validate_store_id(&task.task_id)?;
        self.ensure_dirs()?;
        let path = self.task_path(&task.task_id);
        let normalized_title = normalize_title(task.title.as_deref());
        if normalized_title != task.title {
            let mut normalized = task.clone();
            normalized.title = normalized_title;
            write_json_atomic(&path, &normalized)?;
        } else {
            write_json_atomic(&path, task)?;
        }
        Ok(path)
    }

    pub fn remove_task(&self, task_id: &str) -> Result<bool> {
        validate_store_id(task_id)?;
        let path = self.task_path(task_id);
        if path.is_file() {
            fs::remove_file(&path)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub fn list_tasks(&self) -> Result<Vec<QueuedTask>> {
        let dir = self.queue_dir();
        if !dir.is_dir() {
            return Ok(Vec::new());
        }
        let mut tasks = Vec::new();
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            let raw = match fs::read_to_string(&path) {
                Ok(raw) => raw,
                Err(err) => {
                    eprintln!("Warning: failed to read task {}: {}", path.display(), err);
                    continue;
                }
            };
            let task: QueuedTask = match serde_json::from_str(&raw) {
                Ok(task) => task,
                Err(err) => {
                    eprintln!("Warning: failed to parse task {}: {}", path.display(), err);
                    continue;
                }
            };
            tasks.push(task);
        }
        tasks.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.task_id.cmp(&b.task_id))
        });
        Ok(tasks)
    }

    pub fn write_prompt(&self, run_id: &str, prompt: &str) -> Result<PathBuf> {
        validate_store_id(run_id)?;
        self.ensure_dirs()?;
        let path = self.prompt_path(run_id);
        write_bytes_atomic(&path, prompt.as_bytes())?;
        Ok(path)
    }

    pub fn write_receipt(&self, receipt: &RunReceipt) -> Result<PathBuf> {
        validate_store_id(&receipt.run_id)?;
        self.ensure_dirs()?;
        let path = self.receipt_path(&receipt.run_id);
        let normalized_title = normalize_title(receipt.title.as_deref());
        if normalized_title != receipt.title {
            let mut normalized = receipt.clone();
            normalized.title = normalized_title;
            write_json_atomic(&path, &normalized)?;
        } else {
            write_json_atomic(&path, receipt)?;
        }
        Ok(path)
    }

    pub fn read_receipt(&self, run_id: &str) -> Result<RunReceipt> {
        validate_store_id(run_id)?;
        let path = self.receipt_path(run_id);
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("Failed to read run receipt {}", path.display()))?;
        serde_json::from_str(&raw)
            .with_context(|| format!("Failed to parse run receipt {}", path.display()))
    }

    pub fn mark_receipt_seen(&self, receipt: &mut RunReceipt) {
        if receipt.status != RunStatus::Running && !receipt.seen {
            receipt.seen = true;
            let _ = self.write_receipt(receipt);
        }
    }

    pub fn remove_receipt(&self, run_id: &str) -> Result<bool> {
        validate_store_id(run_id)?;
        let receipt_path = self.receipt_path(run_id);
        let existing_receipt = self.read_receipt(run_id).ok();
        let existed = receipt_path.is_file();
        if existed {
            fs::remove_file(&receipt_path)?;
        }
        let runs_dir = self.runs_dir();
        let mut artifact_paths = vec![
            self.prompt_path(run_id),
            self.log_path(run_id),
            self.session_path(run_id),
        ];
        if let Some(receipt) = existing_receipt {
            for turn in &receipt.turns {
                if validate_store_id(&turn.turn_id).is_ok() {
                    for candidate in [
                        self.prompt_path(&turn.turn_id),
                        self.log_path(&turn.turn_id),
                    ] {
                        if !artifact_paths.contains(&candidate) {
                            artifact_paths.push(candidate);
                        }
                    }
                }
                for path in [&turn.prompt_file, &turn.log_path] {
                    if path.parent() == Some(runs_dir.as_path())
                        && path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|name| {
                                name.strip_suffix(".prompt.md")
                                    .or_else(|| name.strip_suffix(".log"))
                                    .is_some_and(|stem| validate_store_id(stem).is_ok())
                            })
                        && !artifact_paths.contains(path)
                    {
                        artifact_paths.push(path.clone());
                    }
                }
            }
        }
        for path in artifact_paths {
            if path.is_file() {
                let _ = fs::remove_file(path);
            }
        }
        let companion_dir = self.session_companion_dir(run_id);
        if companion_dir.is_dir() {
            let _ = fs::remove_dir_all(companion_dir);
        }
        Ok(existed)
    }

    pub fn list_receipts(&self) -> Result<Vec<RunReceipt>> {
        let dir = self.runs_dir();
        if !dir.is_dir() {
            return Ok(Vec::new());
        }
        let mut receipts = Vec::new();
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            let raw = match fs::read_to_string(&path) {
                Ok(raw) => raw,
                Err(err) => {
                    eprintln!(
                        "Warning: failed to read run receipt {}: {}",
                        path.display(),
                        err
                    );
                    continue;
                }
            };
            let receipt: RunReceipt = match serde_json::from_str(&raw) {
                Ok(receipt) => receipt,
                Err(err) => {
                    eprintln!(
                        "Warning: failed to parse run receipt {}: {}",
                        path.display(),
                        err
                    );
                    continue;
                }
            };
            receipts.push(receipt);
        }
        receipts.sort_by(|a, b| {
            b.started_at
                .cmp(&a.started_at)
                .then_with(|| b.run_id.cmp(&a.run_id))
        });
        Ok(receipts)
    }

    pub fn collect_labels(&self) -> Result<Labels> {
        let mut catalog = Labels::new();
        for task in self.list_tasks()? {
            catalog.merge_from(&task.labels);
        }
        for receipt in self.list_receipts()? {
            catalog.merge_from(&receipt.labels);
        }
        for vals in catalog.0.values_mut() {
            vals.sort();
            vals.dedup();
        }
        Ok(catalog)
    }

    pub fn find_task(&self, id: &str) -> Result<Option<QueuedTask>> {
        if id.is_empty() {
            return Ok(None);
        }
        let tasks = self.list_tasks()?;
        if let Some(exact) = tasks.iter().find(|t| t.task_id == id) {
            return Ok(Some(exact.clone()));
        }
        if let Some(exact_parent) = tasks.iter().find(|t| {
            t.paused_from_run.as_deref() == Some(id) || t.continue_from.as_deref() == Some(id)
        }) {
            return Ok(Some(exact_parent.clone()));
        }
        let matches: Vec<&QueuedTask> =
            tasks.iter().filter(|t| t.task_id.starts_with(id)).collect();
        match matches.as_slice() {
            [only] => return Ok(Some((*only).clone())),
            [] => {}
            _ => bail!("Task ID prefix '{}' is ambiguous", id),
        }
        let parent_matches: Vec<&QueuedTask> = tasks
            .iter()
            .filter(|t| {
                t.paused_from_run
                    .as_deref()
                    .is_some_and(|p| p.starts_with(id))
                    || t.continue_from
                        .as_deref()
                        .is_some_and(|c| c.starts_with(id))
            })
            .collect();
        match parent_matches.as_slice() {
            [only] => Ok(Some((*only).clone())),
            [] => Ok(None),
            _ => bail!("Task ID prefix '{}' is ambiguous", id),
        }
    }

    pub fn find_receipt(&self, id: &str) -> Result<Option<RunReceipt>> {
        if id.is_empty() {
            return Ok(None);
        }
        let receipts = self.list_receipts()?;
        find_receipt_in(&receipts, id)
    }

    pub fn find_receipt_by_task_id(&self, task_id_prefix: &str) -> Result<Option<RunReceipt>> {
        if task_id_prefix.is_empty() {
            return Ok(None);
        }
        let receipts = self.list_receipts()?;
        if let Some(exact_task) = newest_receipt_for_exact_task_id(&receipts, task_id_prefix) {
            return Ok(Some(exact_task.clone()));
        }
        let matches = deduplicate_latest_by_task_id(&receipts, task_id_prefix);
        match matches.as_slice() {
            [only] => Ok(Some((*only).clone())),
            [] => Ok(None),
            _ => bail!("Task ID prefix '{}' is ambiguous", task_id_prefix),
        }
    }

    pub fn find_receipt_by_branch(&self, branch: &str) -> Result<Option<RunReceipt>> {
        if branch.is_empty() {
            return Ok(None);
        }
        let receipts = self.list_receipts()?;
        Ok(select_most_recent_branch_receipt(&receipts, branch))
    }
}

pub fn find_receipt_in(receipts: &[RunReceipt], id: &str) -> Result<Option<RunReceipt>> {
    if id.is_empty() {
        return Ok(None);
    }
    if let Some(exact_run) = receipts.iter().find(|r| r.run_id == id) {
        return Ok(Some(exact_run.clone()));
    }
    if let Some(exact_task) = newest_receipt_for_exact_task_id(receipts, id) {
        return Ok(Some(exact_task.clone()));
    }
    let run_prefix_matches: Vec<&RunReceipt> = receipts
        .iter()
        .filter(|r| r.run_id.starts_with(id))
        .collect();
    match run_prefix_matches.as_slice() {
        [only] => return Ok(Some((*only).clone())),
        [] => {}
        _ => bail!("Run ID prefix '{}' is ambiguous", id),
    }
    let task_prefix_matches = deduplicate_latest_by_task_id(receipts, id);
    match task_prefix_matches.as_slice() {
        [only] => Ok(Some((*only).clone())),
        [] => Ok(None),
        _ => bail!("Run ID prefix '{}' is ambiguous", id),
    }
}

fn receipt_recency_key(r: &RunReceipt) -> (bool, &str, &str) {
    (
        r.status == RunStatus::Running,
        r.started_at.as_str(),
        r.run_id.as_str(),
    )
}

fn receipt_has_exact_task_id(r: &RunReceipt, task_id: &str) -> bool {
    r.task_id == task_id || r.turns.iter().any(|t| t.task_id == task_id)
}

fn newest_receipt_for_exact_task_id<'a>(
    receipts: &'a [RunReceipt],
    task_id: &str,
) -> Option<&'a RunReceipt> {
    receipts
        .iter()
        .filter(|r| receipt_has_exact_task_id(r, task_id))
        .max_by(|a, b| receipt_recency_key(a).cmp(&receipt_recency_key(b)))
}

fn deduplicate_latest_by_task_id<'a>(
    receipts: &'a [RunReceipt],
    task_id_prefix: &str,
) -> Vec<&'a RunReceipt> {
    let mut by_task: BTreeMap<&'a str, &'a RunReceipt> = BTreeMap::new();
    for receipt in receipts {
        let matched_task_ids = std::iter::once(receipt.task_id.as_str())
            .chain(receipt.turns.iter().map(|t| t.task_id.as_str()))
            .filter(|tid| tid.starts_with(task_id_prefix));
        for tid in matched_task_ids {
            match by_task.get(tid) {
                Some(existing) if receipt_recency_key(existing) >= receipt_recency_key(receipt) => {
                }
                _ => {
                    by_task.insert(tid, receipt);
                }
            }
        }
    }
    let mut unique_runs: Vec<&'a RunReceipt> = Vec::new();
    for receipt in by_task.into_values() {
        if !unique_runs.iter().any(|r| r.run_id == receipt.run_id) {
            unique_runs.push(receipt);
        }
    }
    unique_runs
}

pub fn select_most_recent_branch_receipt(
    receipts: &[RunReceipt],
    branch: &str,
) -> Option<RunReceipt> {
    receipts
        .iter()
        .filter(|r| r.branch == branch)
        .max_by(|a, b| {
            (a.status == RunStatus::Running)
                .cmp(&(b.status == RunStatus::Running))
                .then_with(|| a.run_id.cmp(&b.run_id))
                .then_with(|| a.started_at.cmp(&b.started_at))
        })
        .cloned()
}

fn validate_store_id(id: &str) -> Result<()> {
    if id.is_empty()
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        bail!("Invalid store ID '{}'", id);
    }
    Ok(())
}

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let serialized = serde_json::to_string_pretty(value)?;
    write_bytes_atomic(path, serialized.as_bytes())
}

fn write_bytes_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    cli_core::config::atomic_write_file(path, bytes)?;
    Ok(())
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn now_iso8601_utc() -> String {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    format_unix_millis_iso8601_utc(dur.as_secs(), dur.subsec_millis())
}

pub fn format_unix_iso8601_utc(secs: u64) -> String {
    let (year, month, day, hour, minute, second) = unix_secs_to_ymdhms(secs);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        year, month, day, hour, minute, second
    )
}

pub fn format_unix_millis_iso8601_utc(secs: u64, millis: u32) -> String {
    let (year, month, day, hour, minute, second) = unix_secs_to_ymdhms(secs);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        year, month, day, hour, minute, second, millis
    )
}

pub fn parse_iso8601_utc_secs(ts: &str) -> Option<u64> {
    let trimmed = ts.strip_suffix('Z')?;
    let base = match trimmed.split_once('.') {
        Some((prefix, frac)) => {
            if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            prefix
        }
        None => trimmed,
    };
    let bytes = base.as_bytes();
    if bytes.len() != 19
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let year: i64 = base[0..4].parse().ok()?;
    let month: u32 = base[5..7].parse().ok()?;
    let day: u32 = base[8..10].parse().ok()?;
    let hour: u64 = base[11..13].parse().ok()?;
    let minute: u64 = base[14..16].parse().ok()?;
    let second: u64 = base[17..19].parse().ok()?;

    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }

    // Howard Hinnant's days-from-civil algorithm.
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let mp = if month > 2 { month - 3 } else { month + 9 } as u64;
    let doy = (153 * mp + 2) / 5 + day as u64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe as i64 - 719_468;
    if days < 0 {
        return None;
    }
    Some(days as u64 * 86_400 + hour * 3_600 + minute * 60 + second)
}

pub fn format_duration(seconds: u64) -> String {
    if seconds < 60 {
        format!("{}s", seconds)
    } else if seconds < 3_600 {
        format!("{}m{:02}s", seconds / 60, seconds % 60)
    } else {
        let hours = seconds / 3_600;
        let mins = (seconds % 3_600) / 60;
        format!("{}h{:02}m", hours, mins)
    }
}

pub fn generate_sortable_id() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let (year, month, day, hour, minute, second) = unix_secs_to_ymdhms(now.as_secs());
    let millis = now.subsec_millis();
    let mut bytes = [0u8; 3];
    fill_random_bytes(&mut bytes);
    let hex_suffix = format!("{:02x}{:02x}{:02x}", bytes[0], bytes[1], bytes[2]);
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}{:03}-{}",
        year, month, day, hour, minute, second, millis, hex_suffix
    )
}

pub fn generate_uuid_v4() -> String {
    let mut b = [0u8; 16];
    fill_random_bytes(&mut b);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

fn fill_random_bytes(dest: &mut [u8]) {
    #[cfg(unix)]
    if let Ok(mut file) = File::open("/dev/urandom") {
        if file.read_exact(dest).is_ok() {
            return;
        }
    }

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mut state = nanos
        ^ ((std::process::id() as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15))
        ^ (ID_COUNTER
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_mul(0xbf58_476d_1ce4_e5b9));
    for chunk in dest.chunks_mut(8) {
        state = splitmix64(state);
        let bytes = state.to_le_bytes();
        chunk.copy_from_slice(&bytes[..chunk.len()]);
    }
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_iso8601_roundtrip_known_timestamps() {
        assert_eq!(format_unix_iso8601_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(parse_iso8601_utc_secs("1970-01-01T00:00:00Z"), Some(0));

        // 2024-02-29T12:34:56Z (leap day)
        let ts = "2024-02-29T12:34:56Z";
        let secs = parse_iso8601_utc_secs(ts).unwrap();
        assert_eq!(format_unix_iso8601_utc(secs), ts);

        // Fractional milliseconds parse cleanly.
        assert_eq!(
            parse_iso8601_utc_secs("2024-02-29T12:34:56.789Z"),
            Some(secs)
        );
    }

    #[test]
    fn test_generate_uuid_v4_format() {
        let u1 = generate_uuid_v4();
        let u2 = generate_uuid_v4();
        assert_eq!(u1.len(), 36);
        assert_eq!(&u1[14..15], "4");
        assert_ne!(u1, u2);
    }

    #[test]
    fn test_generate_sortable_id_uniqueness() {
        let a = generate_sortable_id();
        let b = generate_sortable_id();
        assert_ne!(a, b);
        assert!(a.len() >= 22);
    }

    #[test]
    fn test_format_duration() {
        assert_eq!(format_duration(42), "42s");
        assert_eq!(format_duration(125), "2m05s");
        assert_eq!(format_duration(3_665), "1h01m");
    }

    #[test]
    fn test_backwards_compatible_deserialization_without_labels() {
        let task_json = r#"{
            "schema_version": 1,
            "task_id": "20261129-0001-abcdef",
            "created_at": "2026-11-29T00:00:00Z",
            "prompt": "Fix bug",
            "branch": null,
            "base": null,
            "profile": null
        }"#;
        let task: QueuedTask = serde_json::from_str(task_json).unwrap();
        assert_eq!(task.title, None);
        assert!(task.labels.is_empty());
        assert!(!task.hold);
        assert_eq!(task.paused_stash_sha, None);
        assert_eq!(task.paused_from_run, None);
        assert_eq!(task.last_error, None);

        let serialized_without_error = serde_json::to_value(&task).unwrap();
        assert!(serialized_without_error.get("last_error").is_none());

        let mut task_with_error = task.clone();
        task_with_error.hold = true;
        task_with_error.last_error = Some("Unknown profile 'bogus'".to_string());
        let encoded_with_error = serde_json::to_string(&task_with_error).unwrap();
        assert!(encoded_with_error.contains("\"last_error\":\"Unknown profile 'bogus'\""));
        let decoded_with_error: QueuedTask = serde_json::from_str(&encoded_with_error).unwrap();
        assert_eq!(decoded_with_error, task_with_error);

        let receipt_json = r#"{
            "schema_version": 1,
            "run_id": "20261129-0002-abcdef",
            "task_id": "20261129-0001-abcdef",
            "cep": "syrah",
            "branch": "saisonnier/run",
            "base": null,
            "start_sha": "0000000",
            "end_sha": null,
            "profile": "pi",
            "prompt_file": "/tmp/p.md",
            "log_path": "/tmp/l.log",
            "session_path": "/tmp/s.jsonl",
            "session_id": "00000000-0000-4000-8000-000000000001",
            "tmux_session": "",
            "started_at": "2026-11-29T00:00:00Z",
            "finished_at": null,
            "exit_code": null,
            "status": "running",
            "summary": null
        }"#;
        let receipt: RunReceipt = serde_json::from_str(receipt_json).unwrap();
        assert_eq!(receipt.title, None);
        assert!(receipt.labels.is_empty());
        assert!(receipt.pr_urls.is_empty());
        assert!(!receipt.pause_requested);
        assert_eq!(receipt.paused_stash_sha, None);
        assert!(receipt.turns.is_empty());
        let synthesized = receipt.effective_turns();
        assert_eq!(synthesized.len(), 1);
        assert_eq!(synthesized[0].turn_id, "20261129-0002-abcdef");
        assert_eq!(synthesized[0].task_id, "20261129-0001-abcdef");
        assert_eq!(synthesized[0].kind, TurnKind::Run);
        assert_eq!(synthesized[0].cep, "syrah");
        assert_eq!(synthesized[0].parcelle, None);
        assert_eq!(synthesized[0].host_key, None);
        assert_eq!(synthesized[0].repo_key, None);
        assert_eq!(synthesized[0].start_sha, "0000000");
        assert_eq!(synthesized[0].status, RunStatus::Running);

        let legacy_with_turns_json = r#"{
            "schema_version": 1,
            "run_id": "20261129-0002-abcdef",
            "task_id": "20261129-0001-abcdef",
            "cep": "syrah",
            "branch": "saisonnier/run",
            "base": null,
            "start_sha": "0000000",
            "end_sha": null,
            "profile": "pi",
            "prompt_file": "/tmp/p.md",
            "log_path": "/tmp/l.log",
            "session_path": "/tmp/s.jsonl",
            "session_id": "00000000-0000-4000-8000-000000000001",
            "tmux_session": "",
            "started_at": "2026-11-29T00:00:00Z",
            "finished_at": null,
            "exit_code": null,
            "status": "running",
            "summary": null,
            "turns": [
                {
                    "turn_id": "20261129-0002-abcdef",
                    "task_id": "20261129-0001-abcdef",
                    "kind": "run",
                    "cep": "syrah",
                    "prompt_file": "/tmp/p.md",
                    "log_path": "/tmp/l.log",
                    "start_sha": "0000000",
                    "end_sha": null,
                    "started_at": "2026-11-29T00:00:00Z",
                    "finished_at": null,
                    "exit_code": null,
                    "status": "running",
                    "summary": null
                }
            ]
        }"#;
        let legacy_with_turns: RunReceipt = serde_json::from_str(legacy_with_turns_json).unwrap();
        assert_eq!(legacy_with_turns.turns.len(), 1);
        assert_eq!(legacy_with_turns.turns[0].parcelle, None);
        assert_eq!(legacy_with_turns.turns[0].host_key, None);
        assert_eq!(legacy_with_turns.turns[0].repo_key, None);
        let reserialized_turn = serde_json::to_value(&legacy_with_turns.turns[0]).unwrap();
        assert!(reserialized_turn.get("parcelle").is_none());
        assert!(reserialized_turn.get("host_key").is_none());
        assert!(reserialized_turn.get("repo_key").is_none());

        let mut interactive_legacy = receipt.clone();
        interactive_legacy.interactive = true;
        assert_eq!(
            interactive_legacy.effective_turns()[0].kind,
            TurnKind::Interactive
        );
        interactive_legacy.ensure_initial_turn_recorded();
        assert_eq!(interactive_legacy.turns.len(), 1);
        interactive_legacy.ensure_initial_turn_recorded();
        assert_eq!(interactive_legacy.turns.len(), 1);

        assert_eq!(normalize_title(None), None);
        assert_eq!(normalize_title(Some("")), None);
        assert_eq!(normalize_title(Some("   \n\t  ")), None);
        assert_eq!(
            normalize_title(Some("  Custom title  ")),
            Some("Custom title".to_string())
        );

        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("my-local-repo");
        fs::create_dir_all(&repo_dir).unwrap();
        let git = git_core::GitRunner::new(&repo_dir, false);
        git.git(&["init", "-b", "main"]).unwrap();

        let fallback_loc = TurnLocation::from_env_and_repo_with(None, None, None, &git, &repo_dir);
        assert_eq!(
            fallback_loc,
            TurnLocation {
                parcelle: None,
                host_key: Some("local".to_string()),
                repo_key: Some("my-local-repo".to_string()),
            }
        );

        git.git(&["remote", "add", "origin", "git@github.com:owner/repo.git"])
            .unwrap();
        let remote_loc = TurnLocation::from_env_and_repo_with(
            Some("  devbox/web-ui  "),
            Some("  devbox  "),
            Some("ignored-fallback"),
            &git,
            &repo_dir,
        );
        assert_eq!(
            remote_loc,
            TurnLocation {
                parcelle: Some("devbox/web-ui".to_string()),
                host_key: Some("devbox".to_string()),
                repo_key: Some("github.com/owner/repo".to_string()),
            }
        );

        let sanitized_loc = TurnLocation::from_env_and_repo_with(
            Some("bad\nparcelle"),
            Some("   "),
            Some("work/web-ui"),
            &git,
            &repo_dir,
        );
        assert_eq!(
            sanitized_loc,
            TurnLocation {
                parcelle: Some("work/web-ui".to_string()),
                host_key: Some("local".to_string()),
                repo_key: Some("github.com/owner/repo".to_string()),
            }
        );
    }

    #[test]
    fn test_labels_serde_supports_vec_and_legacy_comma_separated_strings() {
        let legacy_json = r#"{
            "feature": "auth",
            "depends-on": "3, 5, 3",
            "empty_str": "   ",
            "empty_arr": [],
            "arr": ["v1", "v2", "v1"]
        }"#;
        let parsed: Labels = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(parsed.values_of("feature"), Some(&["auth".to_string()][..]));
        assert_eq!(
            parsed.values_of("depends-on"),
            Some(&["3".to_string(), "5".to_string()][..])
        );
        assert_eq!(
            parsed.values_of("arr"),
            Some(&["v1".to_string(), "v2".to_string()][..])
        );
        assert!(!parsed.contains_key("empty_str"));
        assert!(!parsed.contains_key("empty_arr"));

        let serialized: serde_json::Value = serde_json::to_value(&parsed).unwrap();
        assert_eq!(
            serialized,
            serde_json::json!({
                "arr": ["v1", "v2"],
                "depends-on": ["3", "5"],
                "feature": ["auth"]
            })
        );

        assert!(serde_json::from_str::<Labels>(r#"{"bad key": "val"}"#).is_err());
        assert!(serde_json::from_str::<Labels>(r#"{"feature": ["bad val"]}"#).is_err());
        assert!(serde_json::from_str::<Labels>(r#"{"feature": [""]}"#).is_err());
        assert!(serde_json::from_str::<Labels>(r#"{"feature": "a,,b"}"#).is_err());
    }

    #[test]
    fn test_parse_and_apply_label_specs() {
        let mut labels = Labels::new();
        apply_label_specs(
            &mut labels,
            [
                "feature:auth",
                "+env=staging",
                "url:https://example.com:8443/path?a=1",
            ],
        )
        .unwrap();
        assert_eq!(labels.values_of("feature"), Some(&["auth".to_string()][..]));
        assert_eq!(labels.values_of("env"), Some(&["staging".to_string()][..]));
        assert_eq!(
            labels.values_of("url"),
            Some(&["https://example.com:8443/path?a=1".to_string()][..])
        );

        // Conditional removal with non-matching value leaves key intact.
        apply_label_spec(&mut labels, "-env:prod").unwrap();
        assert_eq!(labels.values_of("env"), Some(&["staging".to_string()][..]));

        // Conditional removal with matching value removes key.
        apply_label_spec(&mut labels, "-env=staging").unwrap();
        assert!(!labels.contains_key("env"));

        // Unconditional removal by key removes key regardless of value.
        apply_label_spec(&mut labels, "-feature").unwrap();
        assert!(!labels.contains_key("feature"));

        // Repeating the same key or using comma-separated values accumulates distinct values
        // and supports multi-value removal.
        apply_label_specs(
            &mut labels,
            ["depends-on:3", "depends-on:5", "depends-on:3"],
        )
        .unwrap();
        assert_eq!(
            labels.values_of("depends-on"),
            Some(&["3".to_string(), "5".to_string()][..])
        );
        assert!(format_labels_display(&labels).contains("depends-on:3, depends-on:5"));
        assert!(format_labels_env(&labels).contains("depends-on:3,depends-on:5"));

        apply_label_spec(&mut labels, "+depends-on:5,7,9").unwrap();
        assert_eq!(
            labels.values_of("depends-on"),
            Some(
                &[
                    "3".to_string(),
                    "5".to_string(),
                    "7".to_string(),
                    "9".to_string()
                ][..]
            )
        );
        apply_label_spec(&mut labels, "-depends-on:3,7").unwrap();
        assert_eq!(
            labels.values_of("depends-on"),
            Some(&["5".to_string(), "9".to_string()][..])
        );
        apply_label_spec(&mut labels, "-depends-on:5,9").unwrap();
        assert!(!labels.contains_key("depends-on"));

        apply_label_spec(&mut labels, "tag:a,b,a").unwrap();
        assert_eq!(
            labels.values_of("tag"),
            Some(&["a".to_string(), "b".to_string()][..])
        );
        apply_label_spec(&mut labels, "-tag").unwrap();
        assert!(!labels.contains_key("tag"));

        // Invalid specs are rejected.
        assert!(parse_label_spec("").is_err());
        assert!(parse_label_spec("missing_sep").is_err());
        assert!(parse_label_spec("+missing_sep").is_err());
        assert!(parse_label_spec(":val").is_err());
        assert!(parse_label_spec("++key:val").is_err());
        assert!(parse_label_spec("-+key").is_err());
        assert!(parse_label_spec("--key:val").is_err());
        assert!(parse_label_spec("bad key:val").is_err());
        assert!(parse_label_spec("bad,key:val").is_err());
        assert!(parse_label_spec("key:").is_err());
        assert!(parse_label_spec("key=").is_err());
        assert!(parse_label_spec("-key:").is_err());
        assert!(parse_label_spec("note:a,,b").is_err());
        assert!(parse_label_spec("note:a,").is_err());
        assert!(parse_label_spec("note:,b").is_err());
        assert!(parse_label_spec("note:a b").is_err());
        assert!(parse_label_spec("note:a,b c").is_err());
    }

    #[test]
    fn test_label_filters_matching_conjunction_and_comma_or_syntax() {
        let mut labels = Labels::new();
        apply_label_specs(&mut labels, ["feature:auth", "env:staging"]).unwrap();

        let f1 = parse_label_filters(["feature:auth", "env", "-legacy", "-env:prod"]).unwrap();
        assert!(matches_label_filters(&labels, &f1));

        let f2 = parse_label_filters(["feature:auth", "-env:staging"]).unwrap();
        assert!(!matches_label_filters(&labels, &f2));

        let f3 = parse_label_filters(["-feature"]).unwrap();
        assert!(!matches_label_filters(&labels, &f3));

        let f4 = parse_label_filters(["missing"]).unwrap();
        assert!(!matches_label_filters(&labels, &f4));

        // Comma-separated filter values in a single -f are OR/IN; repeated -f flags are AND.
        let f_or_match = parse_label_filters(["feature:billing,auth", "env:prod,staging"]).unwrap();
        assert!(matches_label_filters(&labels, &f_or_match));

        let f_or_miss = parse_label_filters(["feature:billing,payments"]).unwrap();
        assert!(!matches_label_filters(&labels, &f_or_miss));

        let f_excl_or_hit = parse_label_filters(["-env:prod,staging"]).unwrap();
        assert!(!matches_label_filters(&labels, &f_excl_or_hit));

        let f_excl_or_miss = parse_label_filters(["-env:prod,dev"]).unwrap();
        assert!(matches_label_filters(&labels, &f_excl_or_miss));

        apply_label_specs(&mut labels, ["depends-on:3", "depends-on:5"]).unwrap();
        let f5 = parse_label_filters(["depends-on:3", "depends-on:5", "-depends-on:4"]).unwrap();
        assert!(matches_label_filters(&labels, &f5));
        let f5_or = parse_label_filters(["depends-on:4,5"]).unwrap();
        assert!(matches_label_filters(&labels, &f5_or));
        let f6 = parse_label_filters(["-depends-on:4,5"]).unwrap();
        assert!(!matches_label_filters(&labels, &f6));

        assert!(parse_label_filter("feature:a,,b").is_err());
        assert!(parse_label_filter("feature:a,").is_err());
        assert!(parse_label_filter("-feature:a,").is_err());
    }

    #[test]
    fn test_select_most_recent_branch_receipt_prioritizes_running_then_latest_run_id() {
        let sample = |run_id: &str, branch: &str, status: RunStatus, started_at: &str| RunReceipt {
            started_at: started_at.to_string(),
            ..RunReceipt::sample_for_test(run_id, "syrah", branch, status)
        };

        let receipts = vec![
            sample(
                "20261128-0001-aaa",
                "feat/target",
                RunStatus::Completed,
                "2026-11-28T00:01:00Z",
            ),
            sample(
                "20261128-0002-bbb",
                "feat/target",
                RunStatus::NoChanges,
                "2026-11-28T00:02:00Z",
            ),
            sample(
                "20261128-0003-ccc",
                "feat/other",
                RunStatus::Running,
                "2026-11-28T00:03:00Z",
            ),
        ];

        let latest = select_most_recent_branch_receipt(&receipts, "feat/target").unwrap();
        assert_eq!(latest.run_id, "20261128-0002-bbb");

        // A Running receipt on the branch wins even if its run_id is older (e.g. resumed run).
        let mut with_running = receipts.clone();
        with_running[0].status = RunStatus::Running;
        let running = select_most_recent_branch_receipt(&with_running, "feat/target").unwrap();
        assert_eq!(running.run_id, "20261128-0001-aaa");

        assert!(select_most_recent_branch_receipt(&receipts, "feat/missing").is_none());
    }

    #[test]
    fn test_run_receipt_elapsed_duration_short_sha_and_first_line_preview() {
        let mut receipt = RunReceipt {
            start_sha: "1234567890abcdef".to_string(),
            started_at: "2026-11-28T00:00:00Z".to_string(),
            ..RunReceipt::sample_for_test(
                "20261128-0001-aaa",
                "syrah",
                "feat/target",
                RunStatus::Running,
            )
        };

        let start = parse_iso8601_utc_secs(&receipt.started_at).unwrap();
        assert_eq!(receipt.elapsed_secs(start + 125), Some(125));
        assert_eq!(receipt.duration_label(start + 125), "2m05s");

        receipt.status = RunStatus::Crashed;
        assert_eq!(receipt.elapsed_secs(start + 125), None);
        assert_eq!(receipt.duration_label(start + 125), "-");

        receipt.status = RunStatus::Completed;
        receipt.finished_at = Some("2026-11-28T00:01:05Z".to_string());
        assert_eq!(receipt.elapsed_secs(start + 999), Some(65));
        assert_eq!(receipt.duration_label(start + 999), "1m05s");

        assert_eq!(short_sha("1234567890abcdef"), "1234567");
        assert_eq!(short_sha("abc"), "abc");
        assert_eq!(short_sha_len("1234567890abcdef", 12), "1234567890ab");

        assert_eq!(
            first_line_preview("\n   \n  First line here  \nSecond line", 60),
            "First line here"
        );
        assert_eq!(first_line_preview("1234567890", 5), "12345...");
        assert_eq!(first_line_preview("   \n\t ", 10), "");

        let tmp = tempfile::TempDir::new().unwrap();
        receipt.prompt_file = tmp.path().join("missing.prompt.md");
        assert_eq!(receipt.display_title_or_prompt_preview(44), None);

        receipt.title = Some("   \n\t  ".to_string());
        assert_eq!(receipt.display_title_or_prompt_preview(44), None);

        let prompt_path = tmp.path().join("run.prompt.md");
        fs::write(
            &prompt_path,
            "\n   \n\t\x07\n  First prompt line with \x1b[32mANSI\x1b[0m...  \nSecond line ignored\n",
        )
        .unwrap();
        receipt.prompt_file = prompt_path.clone();
        assert_eq!(
            receipt.display_title_or_prompt_preview(44),
            Some("First prompt line with ANSI".to_string())
        );

        receipt.title = Some("  Explicit \x1b[1mrun title\x1b[0m  ".to_string());
        assert_eq!(
            receipt.display_title_or_prompt_preview(44),
            Some("Explicit run title".to_string())
        );

        receipt.title = None;
        fs::write(&prompt_path, "   \n\t  \n  ").unwrap();
        assert_eq!(receipt.display_title_or_prompt_preview(44), None);

        let huge_single_line = "A".repeat(128 * 1024);
        fs::write(&prompt_path, &huge_single_line).unwrap();
        let bounded = receipt.display_title_or_prompt_preview(20).unwrap();
        assert_eq!(console::measure_text_width(&bounded), 20);
        assert!(bounded.contains('…'));
    }

    #[test]
    fn test_find_receipt_by_task_id_exact_unique_prefix_and_ambiguous_error() {
        let dir = std::env::temp_dir().join(format!(
            "saisonnier-store-task-id-test-{}",
            generate_sortable_id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let store = VignobleStore::from_git_common_dir(&dir);
        store.ensure_dirs().unwrap();

        let mut r1 = RunReceipt::sample_for_test(
            "20261201-0100-run1",
            "syrah",
            "feat/one",
            RunStatus::Running,
        );
        r1.task_id = "20261201-0001-task-alpha".to_string();

        let mut r2 = RunReceipt::sample_for_test(
            "20261201-0200-run2",
            "merlot",
            "feat/two",
            RunStatus::Completed,
        );
        r2.task_id = "20261201-0001-task-beta".to_string();

        store.write_receipt(&r1).unwrap();
        store.write_receipt(&r2).unwrap();

        // Exact task_id match.
        let exact = store
            .find_receipt_by_task_id("20261201-0001-task-alpha")
            .unwrap()
            .unwrap();
        assert_eq!(exact.run_id, r1.run_id);

        // Unique task_id prefix match.
        let by_prefix = store
            .find_receipt_by_task_id("20261201-0001-task-b")
            .unwrap()
            .unwrap();
        assert_eq!(by_prefix.run_id, r2.run_id);

        // Ambiguous task_id prefix error.
        let ambig_err = store
            .find_receipt_by_task_id("20261201-0001-task")
            .unwrap_err();
        assert_eq!(
            ambig_err.to_string(),
            "Task ID prefix '20261201-0001-task' is ambiguous"
        );

        // Does not match run_id (unlike find_receipt).
        assert!(store
            .find_receipt_by_task_id("20261201-0100")
            .unwrap()
            .is_none());
        assert!(store.find_receipt_by_task_id("").unwrap().is_none());
        assert_eq!(
            store.find_receipt("20261201-0100").unwrap().unwrap().run_id,
            r1.run_id
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_collect_labels_and_complete_label_input_two_stage() {
        let dir = std::env::temp_dir().join(format!(
            "saisonnier-store-complete-labels-test-{}",
            generate_sortable_id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let store = VignobleStore::from_git_common_dir(&dir);
        store.ensure_dirs().unwrap();

        let mut task = QueuedTask::sample_for_test("20261202-0001-t1", "Task 1");
        apply_label_specs(&mut task.labels, ["feature:billing,auth", "area:cli"]).unwrap();
        store.write_task(&task).unwrap();

        let mut receipt = RunReceipt::sample_for_test(
            "20261202-0002-r1",
            "syrah",
            "feat/one",
            RunStatus::Completed,
        );
        apply_label_specs(
            &mut receipt.labels,
            ["feature:auth,autocomplete", "env:staging,prod"],
        )
        .unwrap();
        store.write_receipt(&receipt).unwrap();

        let catalog = store.collect_labels().unwrap();
        assert_eq!(
            catalog.values_of("feature"),
            Some(
                &[
                    "auth".to_string(),
                    "autocomplete".to_string(),
                    "billing".to_string()
                ][..]
            )
        );
        assert_eq!(catalog.values_of("area"), Some(&["cli".to_string()][..]));
        assert_eq!(
            catalog.values_of("env"),
            Some(&["prod".to_string(), "staging".to_string()][..])
        );

        // Stage 1: empty input orders "feature:" first, then alphabetical keys.
        assert_eq!(
            complete_label_input(&catalog, ""),
            vec![
                "feature:".to_string(),
                "area:".to_string(),
                "env:".to_string()
            ]
        );
        assert_eq!(
            complete_label_input(&catalog, "f"),
            vec!["feature:".to_string()]
        );
        assert_eq!(
            complete_label_input(&catalog, "FE"),
            Vec::<String>::new(),
            "stage 1 key matching is exact-case"
        );
        assert_eq!(
            complete_label_input(&catalog, "+"),
            vec![
                "+feature:".to_string(),
                "+area:".to_string(),
                "+env:".to_string()
            ]
        );
        assert_eq!(
            complete_label_input(&catalog, "-e"),
            vec!["-env:".to_string()]
        );

        // Stage 2: value completion with ':' and '=' separators and sign prefixes.
        assert_eq!(
            complete_label_input(&catalog, "feature:"),
            vec![
                "feature:auth".to_string(),
                "feature:autocomplete".to_string(),
                "feature:billing".to_string()
            ]
        );
        assert_eq!(
            complete_label_input(&catalog, "feature:au"),
            vec![
                "feature:auth".to_string(),
                "feature:autocomplete".to_string()
            ]
        );
        assert_eq!(
            complete_label_input(&catalog, "feature:AU"),
            Vec::<String>::new(),
            "stage 2 value matching is exact-case"
        );
        assert_eq!(
            complete_label_input(&catalog, "FEATURE:au"),
            Vec::<String>::new(),
            "stage 2 key lookup is exact-case"
        );
        assert_eq!(
            complete_label_input(&catalog, "+feature=b"),
            vec!["+feature=billing".to_string()]
        );
        assert_eq!(
            complete_label_input(&catalog, "-env:s"),
            vec!["-env:staging".to_string()]
        );

        // Comma-separated multi-value continuations suppress already-selected values.
        assert_eq!(
            complete_label_input(&catalog, "feature:auth,"),
            vec![
                "feature:auth,autocomplete".to_string(),
                "feature:auth,billing".to_string()
            ]
        );
        assert_eq!(
            complete_label_input(&catalog, "-feature=auth,b"),
            vec!["-feature=auth,billing".to_string()]
        );
        assert_eq!(
            complete_label_input(&catalog, "feature:auth,autocomplete,billing,"),
            Vec::<String>::new()
        );

        // Invalid inputs return empty vec.
        assert!(complete_label_input(&catalog, "bad key").is_empty());
        assert!(complete_label_input(&catalog, "++feature").is_empty());
        assert!(complete_label_input(&catalog, "--feature").is_empty());
        assert!(complete_label_input(&catalog, "fe,a").is_empty());
        assert!(complete_label_input(&catalog, "feature:,a").is_empty());
        assert!(complete_label_input(&catalog, "feature:auth,,a").is_empty());
        assert!(complete_label_input(&catalog, "unknown:a").is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_run_status_paused_serde_and_badge() {
        assert_eq!(RunStatus::Paused.as_str(), "paused");
        assert_eq!(RunStatus::Paused.badge(), "⏸");
        assert_eq!(RunStatus::Paused.color(), "yellow");

        let json = serde_json::to_string(&RunStatus::Paused).unwrap();
        assert_eq!(json, "\"paused\"");
        let parsed: RunStatus = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, RunStatus::Paused);

        let mut task = QueuedTask::sample_for_test("20261201-0001-paused", "Resume paused work");
        let default_task_val = serde_json::to_value(&task).unwrap();
        assert!(default_task_val.get("paused_stash_sha").is_none());
        assert!(default_task_val.get("paused_from_run").is_none());

        task.paused_stash_sha = Some("deadbeef".to_string());
        task.paused_from_run = Some("20261201-0001-run1".to_string());
        let populated_task_val = serde_json::to_value(&task).unwrap();
        assert_eq!(populated_task_val["paused_stash_sha"], "deadbeef");
        assert_eq!(populated_task_val["paused_from_run"], "20261201-0001-run1");
        let task_roundtrip: QueuedTask = serde_json::from_value(populated_task_val).unwrap();
        assert_eq!(task_roundtrip, task);

        let mut receipt = RunReceipt::sample_for_test(
            "20261201-0001-run1",
            "syrah",
            "feat/paused",
            RunStatus::Paused,
        );
        let default_receipt_val = serde_json::to_value(&receipt).unwrap();
        assert_eq!(default_receipt_val["status"], "paused");
        assert_eq!(default_receipt_val["pause_requested"], false);
        assert!(default_receipt_val.get("paused_stash_sha").is_none());

        receipt.pause_requested = true;
        receipt.paused_stash_sha = Some("cafebabe".to_string());
        let populated_receipt_val = serde_json::to_value(&receipt).unwrap();
        assert_eq!(populated_receipt_val["pause_requested"], true);
        assert_eq!(populated_receipt_val["paused_stash_sha"], "cafebabe");
        let receipt_roundtrip: RunReceipt = serde_json::from_value(populated_receipt_val).unwrap();
        assert_eq!(receipt_roundtrip, receipt);
    }

    #[test]
    fn test_find_receipt_prioritizes_exact_run_id_and_deduplicates_shared_task_id() {
        let dir = std::env::temp_dir().join(format!(
            "saisonnier-store-find-receipt-test-{}",
            generate_sortable_id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let store = VignobleStore::from_git_common_dir(&dir);
        store.ensure_dirs().unwrap();

        let shared_task_id = "20261201-0010-shared-task";

        let mut paused_run = RunReceipt::sample_for_test(
            "20261201-0010-run1",
            "syrah",
            "feat/shared",
            RunStatus::Paused,
        );
        paused_run.task_id = shared_task_id.to_string();
        paused_run.started_at = "2026-12-01T00:10:00Z".to_string();

        let mut resumed_run = RunReceipt::sample_for_test(
            "20261201-0020-run2",
            "merlot",
            "feat/shared",
            RunStatus::Completed,
        );
        resumed_run.task_id = shared_task_id.to_string();
        resumed_run.started_at = "2026-12-01T00:20:00Z".to_string();

        let mut exact_run_collision = RunReceipt::sample_for_test(
            shared_task_id,
            "pinot",
            "feat/collision",
            RunStatus::Completed,
        );
        exact_run_collision.task_id = "20261201-0099-other-task".to_string();
        exact_run_collision.started_at = "2026-12-01T00:05:00Z".to_string();

        store.write_receipt(&paused_run).unwrap();
        store.write_receipt(&resumed_run).unwrap();
        store.write_receipt(&exact_run_collision).unwrap();

        assert!(store.find_receipt("").unwrap().is_none());
        assert!(find_receipt_in(&store.list_receipts().unwrap(), "")
            .unwrap()
            .is_none());

        let companion_subagent = store
            .session_companion_dir(&exact_run_collision.run_id)
            .join("sub-1/run-0/session.jsonl");
        fs::create_dir_all(companion_subagent.parent().unwrap()).unwrap();
        fs::write(&companion_subagent, "{}\n").unwrap();
        assert!(store
            .session_companion_dir(&exact_run_collision.run_id)
            .is_dir());

        // Tier 1: Exact run_id match wins over exact task_id match.
        let by_exact_run = store.find_receipt(shared_task_id).unwrap().unwrap();
        assert_eq!(by_exact_run.run_id, exact_run_collision.run_id);

        store.remove_receipt(&exact_run_collision.run_id).unwrap();
        assert!(!store
            .session_companion_dir(&exact_run_collision.run_id)
            .exists());

        // Tier 2: Exact task_id match returns the newest receipt across shared task_id runs.
        let by_exact_task = store.find_receipt(shared_task_id).unwrap().unwrap();
        assert_eq!(by_exact_task.run_id, resumed_run.run_id);
        let by_task_helper = store
            .find_receipt_by_task_id(shared_task_id)
            .unwrap()
            .unwrap();
        assert_eq!(by_task_helper.run_id, resumed_run.run_id);

        // A Running receipt on the shared task_id wins even if its timestamp is older.
        let mut paused_running = paused_run.clone();
        paused_running.status = RunStatus::Running;
        store.write_receipt(&paused_running).unwrap();
        assert_eq!(
            store.find_receipt(shared_task_id).unwrap().unwrap().run_id,
            paused_run.run_id
        );
        store.write_receipt(&paused_run).unwrap();

        // Tier 3: Unique run_id prefix resolves before task_id prefix.
        assert_eq!(
            store
                .find_receipt("20261201-0010-run")
                .unwrap()
                .unwrap()
                .run_id,
            paused_run.run_id
        );

        // Tier 4: A task_id prefix deduplicates receipts that share the same task_id.
        let by_task_prefix = store.find_receipt("20261201-0010-shared").unwrap().unwrap();
        assert_eq!(by_task_prefix.run_id, resumed_run.run_id);
        let by_task_prefix_helper = store
            .find_receipt_by_task_id("20261201-0010-shared")
            .unwrap()
            .unwrap();
        assert_eq!(by_task_prefix_helper.run_id, resumed_run.run_id);

        // Distinct task_ids with the same prefix report an ambiguity error.
        let mut second_task_run = RunReceipt::sample_for_test(
            "20261201-0030-run3",
            "syrah",
            "feat/shared-2",
            RunStatus::Completed,
        );
        second_task_run.task_id = "20261201-0010-shared-other".to_string();
        second_task_run.started_at = "2026-12-01T00:30:00Z".to_string();
        store.write_receipt(&second_task_run).unwrap();

        let err = store.find_receipt("20261201-0010-shared").unwrap_err();
        assert_eq!(
            err.to_string(),
            "Run ID prefix '20261201-0010-shared' is ambiguous"
        );
        let task_err = store
            .find_receipt_by_task_id("20261201-0010-shared")
            .unwrap_err();
        assert_eq!(
            task_err.to_string(),
            "Task ID prefix '20261201-0010-shared' is ambiguous"
        );

        // Multi-turn receipt: historical turn task_ids resolve to the session receipt,
        // and remove_receipt cleans up all deduplicated turn prompt/log files in runs_dir.
        let multi_id = "20261201-0040-multi";
        let turn1_task_id = "20261201-0041-turn1-task";
        let turn2_id = "20261201-0042-turn2";
        let turn2_task_id = "20261201-0042-turn2-task";
        let turn1_prompt = store.write_prompt(multi_id, "Turn 1 prompt").unwrap();
        let turn1_log = store.log_path(multi_id);
        fs::write(&turn1_log, "Turn 1 log\n").unwrap();
        let turn2_prompt = store.write_prompt(turn2_id, "Turn 2 prompt").unwrap();
        let turn2_log = store.log_path(turn2_id);
        fs::write(&turn2_log, "Turn 2 log\n").unwrap();
        let session_file = store.session_path(multi_id);
        fs::write(&session_file, "{}\n").unwrap();
        let outside_file = dir.join("outside-keep.log");
        fs::write(&outside_file, "must not be deleted\n").unwrap();

        let mut multi =
            RunReceipt::sample_for_test(multi_id, "syrah", "feat/multi", RunStatus::Completed);
        multi.task_id = turn1_task_id.to_string();
        multi.prompt_file = turn1_prompt.clone();
        multi.log_path = turn1_log.clone();
        multi.session_path = session_file.clone();
        multi.ensure_initial_turn_recorded();
        multi.turns.push(RunTurn {
            turn_id: turn2_id.to_string(),
            task_id: turn2_task_id.to_string(),
            kind: TurnKind::Send,
            cep: "merlot".to_string(),
            parcelle: None,
            host_key: None,
            repo_key: None,
            model: Some("opus".to_string()),
            prompt_file: turn2_prompt.clone(),
            log_path: turn2_log.clone(),
            start_sha: "1111111111111111111111111111111111111111".to_string(),
            end_sha: None,
            started_at: "2026-12-01T00:42:00Z".to_string(),
            finished_at: None,
            exit_code: None,
            status: RunStatus::Running,
            summary: None,
        });
        multi.turns.push(RunTurn {
            turn_id: "../invalid".to_string(),
            task_id: turn2_task_id.to_string(),
            kind: TurnKind::Resume,
            cep: "merlot".to_string(),
            parcelle: None,
            host_key: None,
            repo_key: None,
            model: None,
            prompt_file: outside_file.clone(),
            log_path: outside_file.clone(),
            start_sha: "1111111111111111111111111111111111111111".to_string(),
            end_sha: None,
            started_at: "2026-12-01T00:43:00Z".to_string(),
            finished_at: None,
            exit_code: None,
            status: RunStatus::Running,
            summary: None,
        });
        multi.finalize_active_turn(
            RunStatus::NoChanges,
            Some("1111111111111111111111111111111111111111".to_string()),
            Some("2026-12-01T00:44:00Z".to_string()),
            Some(0),
            Some("Turn 3 summary".to_string()),
        );
        multi.task_id = turn2_task_id.to_string();
        multi.prompt_file = turn2_prompt.clone();
        multi.log_path = turn2_log.clone();
        store.write_receipt(&multi).unwrap();

        assert_eq!(
            store
                .find_receipt_by_task_id(turn1_task_id)
                .unwrap()
                .unwrap()
                .run_id,
            multi_id
        );
        assert_eq!(
            store
                .find_receipt_by_task_id("20261201-0041-turn1")
                .unwrap()
                .unwrap()
                .run_id,
            multi_id
        );
        assert_eq!(
            store.find_receipt(turn1_task_id).unwrap().unwrap().run_id,
            multi_id
        );

        assert!(store.remove_receipt(multi_id).unwrap());
        assert!(!turn1_prompt.exists());
        assert!(!turn1_log.exists());
        assert!(!turn2_prompt.exists());
        assert!(!turn2_log.exists());
        assert!(!session_file.exists());
        assert!(outside_file.exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
