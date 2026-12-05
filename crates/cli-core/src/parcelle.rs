use crate::config::{
    atomic_write_file, discover_cascading_paths_with_context, discover_global_config_paths,
    load_toml_file, PathExpandContext,
};
use crate::error::{CliError, Result};
pub use crate::repo_url::RepoKey;
use git_core::GitRunner;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};
use toml_edit::{value, DocumentMut, Item, Key, Table, Value as TomlValue};

pub const VIGNOBLE_APP_NAME: &str = "vignoble";
pub const PARCELLES_FILE_NAME: &str = "parcelles.toml";
pub const LOCAL_HOST_KEY: &str = "local";

/// Canonical host group identifier (`host_alias`, short SSH host label, or `"local"`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct HostKey(pub String);

impl HostKey {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn local() -> Self {
        Self(LOCAL_HOST_KEY.to_string())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_local(&self) -> bool {
        self.0 == LOCAL_HOST_KEY
    }
}

impl fmt::Display for HostKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for HostKey {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ParcelleConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_alias: Option<String>,
}

impl ParcelleConfig {
    pub fn local(path: impl Into<String>) -> Self {
        Self {
            host: None,
            path: path.into(),
            repo: None,
            host_alias: None,
        }
    }

    pub fn remote(host: impl Into<String>, path: impl Into<String>) -> Self {
        Self {
            host: Some(host.into()),
            path: path.into(),
            repo: None,
            host_alias: None,
        }
    }

    pub fn is_remote(&self) -> bool {
        self.host.as_deref().is_some_and(|h| !h.trim().is_empty())
    }

    pub fn is_local(&self) -> bool {
        !self.is_remote()
    }

    /// Return the host group key (`host_alias`, short label of `host`, or `"local"`).
    pub fn host_key(&self) -> HostKey {
        if let Some(alias) = self
            .host_alias
            .as_deref()
            .map(str::trim)
            .filter(|a| !a.is_empty())
        {
            return HostKey::new(alias);
        }
        if let Some(host) = self
            .host
            .as_deref()
            .map(str::trim)
            .filter(|h| !h.is_empty())
        {
            let label = short_host_label(host);
            if !label.is_empty() {
                return HostKey::new(label);
            }
        }
        HostKey::local()
    }

    /// Return the repository key (`repo` when set, or the directory basename of `path`).
    pub fn repo_key(&self) -> RepoKey {
        if let Some(repo) = self
            .repo
            .as_deref()
            .map(str::trim)
            .filter(|r| !r.is_empty())
        {
            return RepoKey::new(repo);
        }
        RepoKey::dirname_fallback(Path::new(self.path.trim()))
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct PartialParcelleConfig {
    pub host: Option<String>,
    pub path: Option<String>,
    pub repo: Option<String>,
    pub host_alias: Option<String>,
}

/// Reject empty tokens, tokens that start with `-`, and tokens with whitespace or control characters.
pub fn validate_parcelle_token(token: &str, kind: &str) -> Result<()> {
    if token.is_empty() {
        return Err(CliError::Parcelle(format!(
            "Invalid {kind}: value cannot be empty."
        )));
    }
    if token.starts_with('-') {
        return Err(CliError::Parcelle(format!(
            "Invalid {kind} '{token}': value cannot start with '-'."
        )));
    }
    if token.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(CliError::Parcelle(format!(
            "Invalid {kind} '{token}': value cannot contain whitespace or control characters."
        )));
    }
    Ok(())
}

/// Validate an SSH host token such as `devbox` or `user@devbox.example.com`.
pub fn validate_ssh_host(host: &str) -> Result<()> {
    validate_parcelle_token(host, "SSH host")?;
    if host.contains('/') || host.contains('\\') {
        return Err(CliError::Parcelle(format!(
            "Invalid SSH host '{host}': value cannot contain path separators."
        )));
    }
    if let Some((user, hostname)) = host.rsplit_once('@') {
        if user.is_empty() || hostname.is_empty() {
            return Err(CliError::Parcelle(format!(
                "Invalid SSH host '{host}': user and hostname must be non-empty."
            )));
        }
        validate_parcelle_token(user, "SSH user")?;
        validate_parcelle_token(hostname, "SSH hostname")?;
    }
    Ok(())
}

/// Validate a parcelle name for safe use in `<parcelle>:<cep>` specs and config paths.
pub fn validate_parcelle_name(name: &str) -> Result<()> {
    validate_parcelle_token(name, "parcelle name")?;
    if name.contains(':') {
        return Err(CliError::Parcelle(format!(
            "Invalid parcelle name '{name}': value cannot contain ':'."
        )));
    }
    if name.contains('\\') {
        return Err(CliError::Parcelle(format!(
            "Invalid parcelle name '{name}': value cannot contain '\\'."
        )));
    }
    if name.starts_with('/') || name.ends_with('/') {
        return Err(CliError::Parcelle(format!(
            "Invalid parcelle name '{name}': value cannot start or end with '/'."
        )));
    }
    for segment in name.split('/') {
        if segment.is_empty() {
            return Err(CliError::Parcelle(format!(
                "Invalid parcelle name '{name}': value cannot contain empty '/' segments."
            )));
        }
        if segment.starts_with('-') {
            return Err(CliError::Parcelle(format!(
                "Invalid parcelle name '{name}': segment '{segment}' cannot start with '-'."
            )));
        }
        if segment == "." || segment == ".." {
            return Err(CliError::Parcelle(format!(
                "Invalid parcelle name '{name}': value cannot contain '.' or '..' segments."
            )));
        }
    }
    Ok(())
}

/// Extract the short host label from an SSH host string.
/// Keep IPv4 and IPv6 literals intact.
pub fn short_host_label(ssh_host: &str) -> &str {
    let trimmed = ssh_host.trim();
    let host = trimmed.rsplit_once('@').map_or(trimmed, |(_, h)| h);
    if host.is_empty() {
        return host;
    }
    let is_ipv6_or_bracketed = host.contains(':') || host.starts_with('[');
    let is_ipv4 = host.contains('.')
        && host
            .split('.')
            .all(|seg| !seg.is_empty() && seg.chars().all(|c| c.is_ascii_digit()));
    if is_ipv6_or_bracketed || is_ipv4 {
        return host;
    }
    match host.split_once('.') {
        Some((short, _)) if !short.is_empty() => short,
        _ => host,
    }
}

fn is_same_local_parcelle(existing: Option<&ParcelleConfig>, repo_root: &Path) -> bool {
    match existing {
        None => true,
        Some(cfg) => cfg.is_local() && Path::new(&cfg.path) == repo_root,
    }
}

/// Derive a deterministic name (`<repo>` or `<parent>/<repo>`) for a local repository root.
pub fn derive_local_parcelle_name(
    repo_root: &Path,
    existing: &BTreeMap<String, ParcelleConfig>,
) -> Result<String> {
    let repo_name = repo_root
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            CliError::Parcelle(format!(
                "Cannot derive parcelle name from path '{}'.",
                repo_root.display()
            ))
        })?;
    validate_parcelle_name(repo_name)?;

    if is_same_local_parcelle(existing.get(repo_name), repo_root) {
        return Ok(repo_name.to_string());
    }

    if let Some(parent_name) = repo_root
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
    {
        let fallback = format!("{parent_name}/{repo_name}");
        validate_parcelle_name(&fallback)?;
        if is_same_local_parcelle(existing.get(&fallback), repo_root) {
            return Ok(fallback);
        }
        return Err(CliError::Parcelle(format!(
            "Parcelle names '{repo_name}' and '{fallback}' are already in use. Pass '--name <name>' to choose a unique parcelle name."
        )));
    }

    Err(CliError::Parcelle(format!(
        "Parcelle name '{repo_name}' is already in use. Pass '--name <name>' to choose a unique parcelle name."
    )))
}

/// Derive `<short-host>/<repo>` from an SSH host and remote repository path.
pub fn derive_remote_parcelle_name(ssh_host: &str, remote_repo_path: &str) -> Result<String> {
    validate_ssh_host(ssh_host)?;
    let short_host = short_host_label(ssh_host);
    validate_parcelle_token(short_host, "SSH host label")?;

    let trimmed_path = remote_repo_path.trim().trim_end_matches('/');
    let repo_name = trimmed_path.rsplit('/').next().unwrap_or("");
    if repo_name.is_empty() || repo_name == "~" || repo_name == "." || repo_name == ".." {
        return Err(CliError::Parcelle(format!(
            "Cannot derive repository name from remote path '{remote_repo_path}'."
        )));
    }

    let candidate = format!("{short_host}/{repo_name}");
    validate_parcelle_name(&candidate)?;
    Ok(candidate)
}

/// Return true when `raw` starts with a Windows drive prefix (`[A-Za-z]:[/\\]`).
pub fn is_windows_drive_path(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'/' || bytes[2] == b'\\')
}

/// Return true when `raw` starts with an explicit local path prefix (`.`, `..`, `~`, `/`, or a Windows drive letter).
pub fn has_explicit_local_prefix(raw: &str) -> bool {
    if matches!(raw, "." | ".." | "~")
        || raw.starts_with("./")
        || raw.starts_with("../")
        || raw.starts_with('/')
        || raw.starts_with("~/")
        || raw.starts_with(".\\")
        || raw.starts_with("..\\")
        || raw.starts_with("~\\")
    {
        return true;
    }

    is_windows_drive_path(raw)
}

fn normalize_lexical_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Expand `query` into a local filesystem candidate path when `query` has an explicit local prefix,
/// expands to an absolute path, or exists on disk relative to `cwd`.
pub fn expand_local_query_path(
    query: &str,
    cwd: Option<&Path>,
    expand_ctx: Option<&PathExpandContext>,
) -> Option<PathBuf> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return None;
    }
    let expanded = match expand_ctx {
        Some(ctx) => ctx.expand_path(trimmed),
        None => PathBuf::from(trimmed),
    };
    let candidate = if expanded.is_absolute() {
        expanded.clone()
    } else if let Some(dir) = cwd {
        dir.join(&expanded)
    } else {
        expanded.clone()
    };
    if has_explicit_local_prefix(trimmed) || expanded.is_absolute() || candidate.exists() {
        Some(candidate)
    } else {
        None
    }
}

fn normalize_remote_rel_path(path: &str) -> &str {
    let mut s = path.trim().trim_end_matches('/');
    loop {
        if let Some(rest) = s.strip_prefix("~/") {
            s = rest;
        } else if let Some(rest) = s.strip_prefix("./") {
            s = rest;
        } else if let Some(rest) = s.strip_prefix('/') {
            s = rest;
        } else {
            break;
        }
    }
    if matches!(s, "~" | ".") {
        ""
    } else {
        s
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParcelleResolution<'a> {
    pub name: &'a str,
    pub config: &'a ParcelleConfig,
    pub warning: Option<String>,
}

/// Resolve a parcelle query across registered parcelles using optional `cwd`, `~` expansion context, and current repository key.
pub fn resolve_parcelle_in_repo<'a>(
    parcelles: &'a BTreeMap<String, ParcelleConfig>,
    query: &str,
    cwd: Option<&Path>,
    expand_ctx: Option<&PathExpandContext>,
    cwd_repo: Option<&RepoKey>,
) -> Result<ParcelleResolution<'a>> {
    let query = query.trim();
    if query.is_empty() {
        return Err(CliError::Parcelle(
            "Parcelle name cannot be empty.".to_string(),
        ));
    }

    if let Some((name, config)) = parcelles.get_key_value(query) {
        return Ok(ParcelleResolution {
            name: name.as_str(),
            config,
            warning: None,
        });
    }

    let suffix_matches: Vec<(&'a str, &'a ParcelleConfig)> = parcelles
        .iter()
        .filter(|(name, _)| {
            name.rsplit_once('/')
                .is_some_and(|(prefix, repo)| !prefix.is_empty() && repo == query)
        })
        .map(|(name, cfg)| (name.as_str(), cfg))
        .collect();
    if suffix_matches.len() == 1 {
        let (name, config) = suffix_matches[0];
        return Ok(ParcelleResolution {
            name,
            config,
            warning: None,
        });
    }
    if suffix_matches.len() > 1 {
        let names: Vec<&str> = suffix_matches.iter().map(|(n, _)| *n).collect();
        return Err(CliError::Parcelle(format!(
            "Ambiguous parcelle '{query}'. Matching parcelles: {}. Specify the full name.",
            names.join(", ")
        )));
    }

    let host_matches: Vec<(&'a str, &'a ParcelleConfig)> = parcelles
        .iter()
        .filter(|(_, cfg)| {
            let hk = cfg.host_key();
            !hk.is_local() && hk.as_str() == query
        })
        .map(|(name, cfg)| (name.as_str(), cfg))
        .collect();
    if host_matches.len() == 1 {
        let (name, config) = host_matches[0];
        let warning = cwd_repo.and_then(|current_repo| {
            let target_repo = config.repo_key();
            if &target_repo != current_repo {
                Some(format!(
                    "warning: {name} is {target_repo}, not the current repository {current_repo}"
                ))
            } else {
                None
            }
        });
        return Ok(ParcelleResolution {
            name,
            config,
            warning,
        });
    }
    if host_matches.len() > 1 {
        if let Some(current_repo) = cwd_repo {
            let repo_matches: Vec<(&'a str, &'a ParcelleConfig)> = host_matches
                .iter()
                .copied()
                .filter(|(_, cfg)| &cfg.repo_key() == current_repo)
                .collect();
            if repo_matches.len() == 1 {
                let (name, config) = repo_matches[0];
                return Ok(ParcelleResolution {
                    name,
                    config,
                    warning: None,
                });
            }
        }
        let candidates: Vec<String> = host_matches.iter().map(|(n, _)| format!("{n}:")).collect();
        return Err(CliError::Parcelle(format!(
            "Ambiguous parcelle '{query}'. Matching parcelles: {}. Specify the full name.",
            candidates.join(", ")
        )));
    }

    let prefix_matches: Vec<(&'a str, &'a ParcelleConfig)> = parcelles
        .iter()
        .filter(|(name, _)| {
            name.split_once('/')
                .is_some_and(|(host, suffix)| host == query && !suffix.is_empty())
        })
        .map(|(name, cfg)| (name.as_str(), cfg))
        .collect();
    if prefix_matches.len() == 1 {
        let (name, config) = prefix_matches[0];
        return Ok(ParcelleResolution {
            name,
            config,
            warning: None,
        });
    }
    if prefix_matches.len() > 1 {
        let names: Vec<&str> = prefix_matches.iter().map(|(n, _)| *n).collect();
        return Err(CliError::Parcelle(format!(
            "Ambiguous parcelle '{query}'. Matching parcelles: {}. Specify the full name.",
            names.join(", ")
        )));
    }

    if !has_explicit_local_prefix(query) {
        if let Some((q_host, q_path)) = query.split_once(':') {
            let q_host = q_host.trim();
            let q_path = q_path.trim();
            if !q_host.is_empty() && !q_path.is_empty() {
                let q_path_trimmed = q_path.trim_end_matches('/');
                let normalized_rel_path = normalize_remote_rel_path(q_path);
                let derived_name = derive_remote_parcelle_name(q_host, q_path).ok();
                let q_short_host = short_host_label(q_host);

                let mut path_matches: Vec<(&'a str, &'a ParcelleConfig)> = Vec::new();
                let mut derived_matches: Vec<(&'a str, &'a ParcelleConfig)> = Vec::new();

                for (name, cfg) in parcelles {
                    let Some(cfg_host) =
                        cfg.host.as_deref().map(str::trim).filter(|h| !h.is_empty())
                    else {
                        continue;
                    };
                    let host_matches = cfg_host == q_host
                        || (!q_short_host.is_empty() && short_host_label(cfg_host) == q_short_host);
                    if !host_matches {
                        continue;
                    }

                    let cfg_path_trimmed = cfg.path.trim().trim_end_matches('/');
                    let is_exact_path =
                        !q_path_trimmed.is_empty() && cfg_path_trimmed == q_path_trimmed;
                    let is_rel_suffix = !normalized_rel_path.is_empty()
                        && (cfg_path_trimmed.ends_with(&format!("/{normalized_rel_path}"))
                            || normalize_remote_rel_path(cfg_path_trimmed) == normalized_rel_path);

                    if is_exact_path || is_rel_suffix {
                        path_matches.push((name.as_str(), cfg));
                    } else if derived_name.as_deref() == Some(name.as_str()) {
                        derived_matches.push((name.as_str(), cfg));
                    }
                }

                let remote_matches = if !path_matches.is_empty() {
                    path_matches
                } else {
                    derived_matches
                };

                if remote_matches.len() == 1 {
                    let (name, config) = remote_matches[0];
                    return Ok(ParcelleResolution {
                        name,
                        config,
                        warning: None,
                    });
                }
                if remote_matches.len() > 1 {
                    let names: Vec<&str> = remote_matches.iter().map(|(n, _)| *n).collect();
                    return Err(CliError::Parcelle(format!(
                        "Ambiguous parcelle '{query}'. Matching parcelles: {}. Specify the full name.",
                        names.join(", ")
                    )));
                }
            }
        }
    }

    if let Some(candidate) = expand_local_query_path(query, cwd, expand_ctx) {
        let mut local_candidates: Vec<PathBuf> = Vec::new();
        let mut push_candidate = |p: &Path| {
            let lexical = normalize_lexical_path(p);
            if !local_candidates.contains(&lexical) {
                local_candidates.push(lexical);
            }
            if let Ok(canon) = p.canonicalize() {
                if !local_candidates.contains(&canon) {
                    local_candidates.push(canon);
                }
            }
        };

        push_candidate(&candidate);

        if candidate.exists() {
            let probe_dir = if candidate.is_dir() {
                Some(candidate.as_path())
            } else {
                candidate.parent().filter(|p| p.is_dir())
            };
            if let Some(dir) = probe_dir {
                let git = GitRunner::new(dir, false);
                if has_explicit_local_prefix(query) {
                    if let Ok(main_root) = git.main_repo_root() {
                        push_candidate(&main_root);
                    }
                } else if let Ok(wt_top) = git.ensure_git_repository() {
                    let cand_canon = candidate
                        .canonicalize()
                        .unwrap_or_else(|_| candidate.clone());
                    let top_canon = wt_top.canonicalize().unwrap_or(wt_top);
                    if cand_canon == top_canon {
                        if let Ok(main_root) = git.main_repo_root() {
                            push_candidate(&main_root);
                        }
                    }
                }
            }
        }

        let local_matches: Vec<(&'a str, &'a ParcelleConfig)> = parcelles
            .iter()
            .filter(|(_, cfg)| {
                if !cfg.is_local() {
                    return false;
                }
                let raw_cfg_path = cfg.path.trim();
                if raw_cfg_path.is_empty() {
                    return false;
                }
                let expanded_cfg = match expand_ctx {
                    Some(ctx) => ctx.expand_path(raw_cfg_path),
                    None => PathBuf::from(raw_cfg_path),
                };
                let cfg_lexical = normalize_lexical_path(&expanded_cfg);
                if local_candidates.contains(&cfg_lexical) {
                    return true;
                }
                if let Ok(cfg_canon) = expanded_cfg.canonicalize() {
                    if local_candidates.contains(&cfg_canon) {
                        return true;
                    }
                }
                false
            })
            .map(|(name, cfg)| (name.as_str(), cfg))
            .collect();

        if local_matches.len() == 1 {
            let (name, config) = local_matches[0];
            return Ok(ParcelleResolution {
                name,
                config,
                warning: None,
            });
        }
        if local_matches.len() > 1 {
            let names: Vec<&str> = local_matches.iter().map(|(n, _)| *n).collect();
            return Err(CliError::Parcelle(format!(
                "Ambiguous parcelle '{query}'. Matching parcelles: {}. Specify the full name.",
                names.join(", ")
            )));
        }
    }

    if parcelles.is_empty() {
        return Err(CliError::Parcelle(format!(
            "Unknown parcelle '{query}'. Configure [parcelle.{query}] with 'host' and 'path' in ~/.config/vignoble/config.toml."
        )));
    }

    let names: Vec<&str> = parcelles.keys().map(String::as_str).collect();
    Err(CliError::Parcelle(format!(
        "Unknown parcelle '{query}'. Configured parcelles: {}",
        names.join(", ")
    )))
}

/// Resolve a parcelle query across registered parcelles using optional `cwd` and `~` expansion context.
pub fn resolve_parcelle_with_context<'a>(
    parcelles: &'a BTreeMap<String, ParcelleConfig>,
    query: &str,
    cwd: Option<&Path>,
    expand_ctx: Option<&PathExpandContext>,
) -> Result<(&'a str, &'a ParcelleConfig)> {
    resolve_parcelle_in_repo(parcelles, query, cwd, expand_ctx, None).map(|r| (r.name, r.config))
}

/// Resolve a parcelle query across exact match, unique repository suffix, host key, unique name prefix, remote `[user@]host:path`, or local path.
pub fn resolve_parcelle<'a>(
    parcelles: &'a BTreeMap<String, ParcelleConfig>,
    query: &str,
) -> Result<(&'a str, &'a ParcelleConfig)> {
    let cwd = std::env::current_dir().ok();
    let expand_ctx = PathExpandContext::from_env().ok();
    resolve_parcelle_with_context(parcelles, query, cwd.as_deref(), expand_ctx.as_ref())
}

/// Alias for `resolve_parcelle`.
pub fn resolve_parcelle_name<'a>(
    parcelles: &'a BTreeMap<String, ParcelleConfig>,
    query: &str,
) -> Result<(&'a str, &'a ParcelleConfig)> {
    resolve_parcelle(parcelles, query)
}

/// Split a `<parcelle>[:<cep>]` target into the parcelle query and optional cep name.
pub fn parse_parcelle_cep_target(target: &str) -> (&str, Option<&str>) {
    let trimmed = target.trim();
    let Some((first_left, first_right)) = trimmed.split_once(':') else {
        return (trimmed, None);
    };
    let first_left = first_left.trim();
    let first_right = first_right.trim();
    if first_right.is_empty() {
        return (first_left, None);
    }

    if let Some((host_and_path, cep)) = trimmed.rsplit_once(':') {
        if host_and_path.contains(':') {
            let cep = cep.trim();
            return (
                host_and_path.trim(),
                if cep.is_empty() { None } else { Some(cep) },
            );
        }
    }

    if first_right.contains('/')
        || first_right.starts_with('~')
        || first_right.starts_with('.')
        || first_left.contains('@')
    {
        return (trimmed, None);
    }

    (first_left, Some(first_right))
}

/// Alias for `parse_parcelle_cep_target`.
pub fn split_parcelle_cep_target(target: &str) -> (&str, Option<&str>) {
    parse_parcelle_cep_target(target)
}

/// Return the default path to `parcelles.toml` under `XDG_CONFIG_HOME` or `~/.config/vignoble`.
pub fn default_parcelles_toml_path(expand_ctx: &PathExpandContext) -> PathBuf {
    if let Some(xdg) = expand_ctx
        .env_overrides
        .get("XDG_CONFIG_HOME")
        .map(String::as_str)
        .filter(|v| !v.is_empty())
        .map(|v| expand_ctx.expand_path(v))
    {
        return xdg.join(VIGNOBLE_APP_NAME).join(PARCELLES_FILE_NAME);
    }
    expand_ctx
        .home_dir
        .join(".config")
        .join(VIGNOBLE_APP_NAME)
        .join(PARCELLES_FILE_NAME)
}

/// Return existing `parcelles.toml` paths from lowest to highest precedence.
pub fn discover_parcelles_toml_paths(expand_ctx: &PathExpandContext) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    candidates.push(
        expand_ctx
            .home_dir
            .join(".config")
            .join(VIGNOBLE_APP_NAME)
            .join(PARCELLES_FILE_NAME),
    );
    if let Some(xdg) = expand_ctx
        .env_overrides
        .get("XDG_CONFIG_HOME")
        .map(String::as_str)
        .filter(|v| !v.is_empty())
        .map(|v| expand_ctx.expand_path(v))
    {
        candidates.push(xdg.join(VIGNOBLE_APP_NAME).join(PARCELLES_FILE_NAME));
    }
    if dirs::home_dir().as_ref() == Some(&expand_ctx.home_dir) {
        if let Some(os_cfg) = dirs::config_dir() {
            candidates.push(os_cfg.join(VIGNOBLE_APP_NAME).join(PARCELLES_FILE_NAME));
        }
    }

    let mut seen = HashSet::new();
    let mut existing = Vec::new();
    for path in candidates {
        if path.is_file() {
            let canonical = path.canonicalize().unwrap_or_else(|_| path.clone());
            if seen.insert(canonical) {
                existing.push(path);
            }
        }
    }
    existing
}

/// Return the highest-precedence existing `parcelles.toml` path, or `default_parcelles_toml_path`.
pub fn writable_parcelles_toml_path(expand_ctx: &PathExpandContext) -> PathBuf {
    discover_parcelles_toml_paths(expand_ctx)
        .into_iter()
        .last()
        .unwrap_or_else(|| default_parcelles_toml_path(expand_ctx))
}

fn canonicalize_or_keep(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// Expand and canonicalize local parcelle paths in `registered`.
pub fn normalize_registered_local_paths(
    registered: &BTreeMap<String, ParcelleConfig>,
    expand_ctx: &PathExpandContext,
) -> BTreeMap<String, ParcelleConfig> {
    registered
        .iter()
        .map(|(name, cfg)| {
            let mut normalized = cfg.clone();
            if normalized.is_local() {
                let expanded = expand_ctx.expand_path(normalized.path.trim());
                let canonical = canonicalize_or_keep(&expanded);
                normalized.path = canonical.to_string_lossy().into_owned();
            }
            (name.clone(), normalized)
        })
        .collect()
}

/// Find the local parcelle name that matches `main_repo_root` in `normalized_registered`.
pub fn find_local_parcelle_name(
    normalized_registered: &BTreeMap<String, ParcelleConfig>,
    main_repo_root: &Path,
) -> Option<String> {
    let target_canon = canonicalize_or_keep(main_repo_root);
    normalized_registered.iter().find_map(|(name, cfg)| {
        if !cfg.is_local() {
            return None;
        }
        let cfg_path = Path::new(&cfg.path);
        let matches = cfg_path == main_repo_root || cfg_path == target_canon;
        matches.then_some(name.clone())
    })
}

/// Load registered parcelles and return the local parcelle name that matches `main_repo_root`.
pub fn infer_local_parcelle_name(
    main_repo_root: &Path,
    expand_ctx: &PathExpandContext,
) -> Option<String> {
    let registered = load_registered_parcelles(expand_ctx).ok()?;
    let normalized = normalize_registered_local_paths(&registered, expand_ctx);
    find_local_parcelle_name(&normalized, main_repo_root)
}

/// Resolve the repository key for `cwd` from a planted local parcelle in `parcelles` or from the local `origin` remote.
pub fn cwd_repo_key(
    parcelles: &BTreeMap<String, ParcelleConfig>,
    cwd: &Path,
    expand_ctx: Option<&PathExpandContext>,
    debug: bool,
) -> Option<RepoKey> {
    let git = GitRunner::new(cwd, debug);
    let main_root = git.main_repo_root().ok()?;
    let normalized;
    let lookup_map = match expand_ctx {
        Some(ctx) => {
            normalized = normalize_registered_local_paths(parcelles, ctx);
            &normalized
        }
        None => parcelles,
    };
    if let Some(name) = find_local_parcelle_name(lookup_map, &main_root) {
        if let Some(cfg) = lookup_map.get(&name) {
            return Some(cfg.repo_key());
        }
    }
    Some(crate::repo_url::resolve_origin_repo_key(&git, &main_root))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ParcelleFileSection {
    parcelle: BTreeMap<String, PartialParcelleConfig>,
}

/// Merge partial parcelle definitions into the target map.
pub fn apply_partial_parcelles(
    target: &mut BTreeMap<String, ParcelleConfig>,
    partial: BTreeMap<String, PartialParcelleConfig>,
    expand_ctx: &PathExpandContext,
) {
    for (name, p) in partial {
        if let Some(existing) = target.get_mut(&name) {
            if let Some(host_raw) = p.host {
                let trimmed = host_raw.trim();
                existing.host = if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                };
            }
            if let Some(path_raw) = p.path {
                let trimmed = path_raw.trim();
                if !trimmed.is_empty() {
                    existing.path = if existing.is_remote() {
                        trimmed.to_string()
                    } else {
                        expand_ctx.expand_str(trimmed)
                    };
                }
            } else if !existing.is_remote() {
                existing.path = expand_ctx.expand_str(&existing.path);
            }
            if let Some(repo_raw) = p.repo {
                let trimmed = repo_raw.trim();
                existing.repo = if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                };
            }
            if let Some(alias_raw) = p.host_alias {
                let trimmed = alias_raw.trim();
                existing.host_alias = if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                };
            }
            continue;
        }

        let Some(path_raw) = p
            .path
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let host = p
            .host
            .map(|h| h.trim().to_string())
            .filter(|h| !h.is_empty());
        let repo = p
            .repo
            .map(|r| r.trim().to_string())
            .filter(|r| !r.is_empty());
        let host_alias = p
            .host_alias
            .map(|a| a.trim().to_string())
            .filter(|a| !a.is_empty());
        let resolved_path = if host.is_some() {
            path_raw
        } else {
            expand_ctx.expand_str(&path_raw)
        };
        target.insert(
            name,
            ParcelleConfig {
                host,
                path: resolved_path,
                repo,
                host_alias,
            },
        );
    }
}

/// Load parcelle definitions from a single TOML file.
pub fn load_parcelles_from_toml_file(
    path: &Path,
    expand_ctx: &PathExpandContext,
) -> Result<BTreeMap<String, ParcelleConfig>> {
    if !path.is_file() {
        return Ok(BTreeMap::new());
    }
    let parsed: ParcelleFileSection = load_toml_file(path)?;
    let mut parcelles = BTreeMap::new();
    apply_partial_parcelles(&mut parcelles, parsed.parcelle, expand_ctx);
    Ok(parcelles)
}

/// Load and merge registered parcelles from global config files and `parcelles.toml`.
pub fn load_registered_parcelles(
    expand_ctx: &PathExpandContext,
) -> Result<BTreeMap<String, ParcelleConfig>> {
    let mut parcelles = BTreeMap::new();
    for path in discover_global_config_paths(VIGNOBLE_APP_NAME, expand_ctx) {
        let parsed: ParcelleFileSection = load_toml_file(&path)?;
        apply_partial_parcelles(&mut parcelles, parsed.parcelle, expand_ctx);
    }
    for path in discover_parcelles_toml_paths(expand_ctx) {
        let parsed: ParcelleFileSection = load_toml_file(&path)?;
        apply_partial_parcelles(&mut parcelles, parsed.parcelle, expand_ctx);
    }
    Ok(parcelles)
}

/// Load registered parcelles plus any repo-local `[parcelle.<name>]` entries from cascading configs.
pub fn load_completable_parcelles(
    cwd: &Path,
    expand_ctx: &PathExpandContext,
) -> Result<BTreeMap<String, ParcelleConfig>> {
    let main_root = GitRunner::new(cwd, false).main_repo_root().ok();
    let mut parcelles = BTreeMap::new();
    for path in discover_cascading_paths_with_context(
        VIGNOBLE_APP_NAME,
        cwd,
        main_root.as_deref(),
        None,
        Some(expand_ctx),
    ) {
        if let Ok(parsed) = load_toml_file::<ParcelleFileSection>(&path) {
            apply_partial_parcelles(&mut parcelles, parsed.parcelle, expand_ctx);
        }
    }
    Ok(parcelles)
}

pub const REMOTE_COMPLETION_TIMEOUT: Duration = Duration::from_millis(300);

/// Complete a parcelle name or `<parcelle>:<cep>` target against `parcelles`.
pub fn complete_parcelle_input(
    parcelles: &BTreeMap<String, ParcelleConfig>,
    raw_input: &str,
    cwd: Option<&Path>,
    expand_ctx: Option<&PathExpandContext>,
) -> Vec<String> {
    complete_parcelle_input_with_ssh(
        parcelles,
        raw_input,
        cwd,
        expand_ctx,
        None,
        None,
        REMOTE_COMPLETION_TIMEOUT,
    )
}

/// Complete a parcelle name or `<parcelle>:<cep>` target with optional SSH overrides and a timeout.
pub fn complete_parcelle_input_with_ssh(
    parcelles: &BTreeMap<String, ParcelleConfig>,
    raw_input: &str,
    cwd: Option<&Path>,
    expand_ctx: Option<&PathExpandContext>,
    ssh_program: Option<&Path>,
    control_dir: Option<&Path>,
    timeout: Duration,
) -> Vec<String> {
    if raw_input
        .chars()
        .any(|c| c.is_whitespace() || c.is_control())
    {
        return Vec::new();
    }

    if let Some((parcelle_prefix, cep_prefix)) = raw_input.split_once(':') {
        if parcelle_prefix.is_empty() || cep_prefix.contains(':') {
            return Vec::new();
        }
        let cwd_repo = cwd.and_then(|dir| cwd_repo_key(parcelles, dir, expand_ctx, false));
        let Ok(resolution) = resolve_parcelle_in_repo(
            parcelles,
            parcelle_prefix,
            cwd,
            expand_ctx,
            cwd_repo.as_ref(),
        ) else {
            return Vec::new();
        };
        let cfg = resolution.config;
        let raw_path = cfg.path.trim();
        if raw_path.is_empty() {
            return Vec::new();
        }
        let worktrees =
            if let Some(host) = cfg.host.as_deref().map(str::trim).filter(|h| !h.is_empty()) {
                let deadline = Instant::now() + timeout;
                let quoted_dir = crate::ssh::quote_remote_target_dir(raw_path);
                let remote_cmd = format!("cd -- {quoted_dir} && git worktree list --porcelain");
                let mut builder = crate::ssh::SshCommandBuilder::new(host, remote_cmd)
                    .mode(crate::ssh::SshMode::Background);
                if let Some(prog) = ssh_program {
                    builder = builder.ssh_program(prog);
                }
                if let Some(dir) = control_dir {
                    builder = builder.control_dir(dir);
                }
                let check_budget = deadline.saturating_duration_since(Instant::now());
                if !crate::ssh::ssh_control_master_live(&builder, check_budget) {
                    return Vec::new();
                }
                let run_budget = deadline.saturating_duration_since(Instant::now());
                let Some(output) = crate::ssh::run_ssh_bounded(&builder, run_budget) else {
                    return Vec::new();
                };
                if !output.status.success() {
                    return Vec::new();
                }
                let stdout = output.stdout_lossy();
                git_core::worktree::parse_porcelain_worktrees(&stdout, None)
            } else {
                let local_path = match expand_ctx {
                    Some(ctx) => ctx.expand_path(raw_path),
                    None => PathBuf::from(raw_path),
                };
                let git = GitRunner::new(&local_path, false);
                let Ok(worktrees) = git_core::worktree::list_worktrees(&git) else {
                    return Vec::new();
                };
                worktrees
            };
        let mut names: Vec<String> = worktrees
            .into_iter()
            .filter(|wt| !wt.short_name.is_empty() && wt.short_name.starts_with(cep_prefix))
            .map(|wt| format!("{parcelle_prefix}:{}", wt.short_name))
            .collect();
        names.sort();
        names.dedup();
        return names;
    }

    let mut out: Vec<String> = parcelles
        .keys()
        .filter(|name| name.starts_with(raw_input))
        .cloned()
        .collect();

    if !raw_input.is_empty() && !raw_input.contains('/') {
        for name in parcelles.keys() {
            let Some((_, short)) = name.rsplit_once('/') else {
                continue;
            };
            if !short.starts_with(raw_input) || parcelles.contains_key(short) {
                continue;
            }
            let suffix = format!("/{short}");
            let count = parcelles.keys().filter(|k| k.ends_with(&suffix)).count();
            if count == 1 && !out.iter().any(|existing| existing == short) {
                out.push(short.to_string());
            }
        }
    }

    out.sort();
    out.dedup();
    out
}

pub fn parse_internal_complete_subcommand(
    args: &[OsString],
    subcmd: &str,
) -> Option<(String, Option<String>, usize)> {
    let mut parcelle: Option<String> = None;
    let mut idx = 1;
    let mut found = false;
    while idx < args.len() {
        let s = args[idx].to_str()?;
        if s == subcmd {
            found = true;
            idx += 1;
            break;
        } else if s == "-d" || s == "--debug" {
            idx += 1;
        } else if s == "-f" || s == "--filter" {
            idx += 1;
            let _ = args.get(idx)?.to_str()?;
            idx += 1;
        } else if s.starts_with("--filter=") || s.starts_with("-f=") {
            idx += 1;
        } else if s == "-P" || s == "--parcelle" {
            idx += 1;
            let val = args.get(idx)?.to_str()?.trim();
            if !val.is_empty() {
                parcelle = Some(val.to_string());
            }
            idx += 1;
        } else {
            let val = s
                .strip_prefix("--parcelle=")
                .or_else(|| s.strip_prefix("-P="))?;
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                parcelle = Some(trimmed.to_string());
            }
            idx += 1;
        }
    }
    if !found {
        return None;
    }
    if args.get(idx).and_then(|s| s.to_str()) == Some("--") {
        idx += 1;
    }
    let raw_input = if idx < args.len() {
        let val = args[idx].to_str()?.to_string();
        idx += 1;
        val
    } else {
        String::new()
    };
    Some((raw_input, parcelle, idx))
}

pub fn try_parse_internal_complete_parcelles(args: &[OsString]) -> Option<String> {
    parse_internal_complete_subcommand(args, "complete-parcelles")
        .map(|(raw_input, _, _)| raw_input)
}

pub fn execute_complete_parcelles(raw_input: &str) {
    let Ok(expand_ctx) = PathExpandContext::from_env() else {
        return;
    };
    let cwd = std::env::current_dir().unwrap_or_default();
    let Ok(parcelles) = load_completable_parcelles(&cwd, &expand_ctx) else {
        return;
    };
    for candidate in complete_parcelle_input(&parcelles, raw_input, Some(&cwd), Some(&expand_ctx)) {
        println!("{candidate}");
    }
}

fn quoted_toml_key(name: &str) -> Key {
    let quoted = TomlValue::from(name).to_string();
    quoted.parse::<Key>().unwrap_or_else(|_| Key::new(name))
}

/// Insert or update a parcelle entry in a TOML file with a quoted table key.
pub fn upsert_parcelle_in_toml_file(path: &Path, name: &str, cfg: &ParcelleConfig) -> Result<()> {
    validate_parcelle_name(name)?;
    let host_trimmed = cfg.host.as_deref().map(str::trim).filter(|h| !h.is_empty());
    if let Some(host) = host_trimmed {
        validate_ssh_host(host)?;
    }
    let path_trimmed = cfg.path.trim();
    if path_trimmed.is_empty() {
        return Err(CliError::Parcelle(format!(
            "Invalid parcelle '{name}': path cannot be empty."
        )));
    }
    let repo_trimmed = cfg.repo.as_deref().map(str::trim).filter(|r| !r.is_empty());
    let host_alias_trimmed = cfg
        .host_alias
        .as_deref()
        .map(str::trim)
        .filter(|a| !a.is_empty());

    let mut doc = if path.exists() {
        let raw = fs::read_to_string(path).map_err(|e| CliError::ConfigLoad {
            path: path.display().to_string(),
            error: e.to_string(),
        })?;
        raw.parse::<DocumentMut>()
            .map_err(|e| CliError::ConfigLoad {
                path: path.display().to_string(),
                error: e.to_string(),
            })?
    } else {
        DocumentMut::new()
    };

    if !doc.contains_key("parcelle") {
        let mut parent = Table::new();
        parent.set_implicit(true);
        doc.insert("parcelle", Item::Table(parent));
    }
    let Some(parent_table) = doc["parcelle"].as_table_mut() else {
        return Err(CliError::ConfigWrite {
            path: path.display().to_string(),
            error: "'parcelle' key in TOML document is not a table".to_string(),
        });
    };
    parent_table.set_implicit(true);

    if let Some(existing_table) = parent_table.get_mut(name).and_then(Item::as_table_mut) {
        existing_table.set_implicit(false);
        match host_trimmed {
            Some(host) => {
                existing_table["host"] = value(host);
            }
            None => {
                existing_table.remove("host");
            }
        }
        existing_table["path"] = value(path_trimmed);
        let has_existing_repo = existing_table
            .get("repo")
            .and_then(Item::as_str)
            .is_some_and(|r| !r.trim().is_empty());
        if !has_existing_repo {
            if let Some(repo) = repo_trimmed {
                existing_table["repo"] = value(repo);
            }
        }
        let has_existing_host_alias = existing_table
            .get("host_alias")
            .and_then(Item::as_str)
            .is_some_and(|a| !a.trim().is_empty());
        if !has_existing_host_alias {
            if let Some(alias) = host_alias_trimmed {
                existing_table["host_alias"] = value(alias);
            }
        }
    } else {
        let mut entry_table = Table::new();
        entry_table.set_implicit(false);
        if let Some(host) = host_trimmed {
            entry_table["host"] = value(host);
        }
        entry_table["path"] = value(path_trimmed);
        if let Some(repo) = repo_trimmed {
            entry_table["repo"] = value(repo);
        }
        if let Some(alias) = host_alias_trimmed {
            entry_table["host_alias"] = value(alias);
        }
        let key = quoted_toml_key(name);
        parent_table.insert_formatted(&key, Item::Table(entry_table));
    }

    atomic_write_file(path, doc.to_string().as_bytes())
}

/// Set `repo` on one or more parcelle entries in a TOML file in a single read-modify-write pass.
/// Skip entries that already have a non-empty `repo` unless `force` is true.
pub fn set_parcelle_repo_in_toml_file<S: AsRef<str>>(
    path: &Path,
    updates: &[(S, RepoKey)],
    force: bool,
) -> Result<()> {
    let mut normalized_updates: Vec<(&str, &str)> = Vec::new();
    for (raw_name, repo_key) in updates {
        let name = raw_name.as_ref();
        validate_parcelle_name(name)?;
        let repo_trimmed = repo_key.as_str().trim();
        if !repo_trimmed.is_empty() {
            normalized_updates.push((name, repo_trimmed));
        }
    }
    if normalized_updates.is_empty() {
        return Ok(());
    }

    let mut doc = if path.exists() {
        let raw = fs::read_to_string(path).map_err(|e| CliError::ConfigLoad {
            path: path.display().to_string(),
            error: e.to_string(),
        })?;
        raw.parse::<DocumentMut>()
            .map_err(|e| CliError::ConfigLoad {
                path: path.display().to_string(),
                error: e.to_string(),
            })?
    } else {
        DocumentMut::new()
    };

    if !doc.contains_key("parcelle") {
        let mut parent = Table::new();
        parent.set_implicit(true);
        doc.insert("parcelle", Item::Table(parent));
    }
    let Some(parent_table) = doc["parcelle"].as_table_mut() else {
        return Err(CliError::ConfigWrite {
            path: path.display().to_string(),
            error: "'parcelle' key in TOML document is not a table".to_string(),
        });
    };
    parent_table.set_implicit(true);

    let mut changed = false;
    for (name, repo_trimmed) in normalized_updates {
        if let Some(existing_table) = parent_table.get_mut(name).and_then(Item::as_table_mut) {
            let has_existing_repo = existing_table
                .get("repo")
                .and_then(Item::as_str)
                .is_some_and(|r| !r.trim().is_empty());
            if has_existing_repo && !force {
                continue;
            }
            existing_table.set_implicit(false);
            existing_table["repo"] = value(repo_trimmed);
            changed = true;
        } else {
            let mut entry_table = Table::new();
            entry_table.set_implicit(false);
            entry_table["repo"] = value(repo_trimmed);
            let key = quoted_toml_key(name);
            parent_table.insert_formatted(&key, Item::Table(entry_table));
            changed = true;
        }
    }

    if !changed {
        return Ok(());
    }

    atomic_write_file(path, doc.to_string().as_bytes())
}

/// Remove a parcelle entry from a TOML file and return true when the entry existed.
pub fn remove_parcelle_from_toml_file(path: &Path, name: &str) -> Result<bool> {
    if !path.exists() {
        return Ok(false);
    }

    let raw = fs::read_to_string(path).map_err(|e| CliError::ConfigLoad {
        path: path.display().to_string(),
        error: e.to_string(),
    })?;
    let mut doc = raw
        .parse::<DocumentMut>()
        .map_err(|e| CliError::ConfigLoad {
            path: path.display().to_string(),
            error: e.to_string(),
        })?;

    let Some(parent_table) = doc.get_mut("parcelle").and_then(Item::as_table_mut) else {
        return Ok(false);
    };
    if parent_table.remove(name).is_none() {
        return Ok(false);
    }
    parent_table.set_implicit(true);

    atomic_write_file(path, doc.to_string().as_bytes())?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parcelle_config_local_and_remote_predicates() {
        let local = ParcelleConfig::local("/Users/dev/web-ui");
        assert!(local.is_local());
        assert!(!local.is_remote());

        let remote = ParcelleConfig::remote("user@devbox", "/home/user/web-ui");
        assert!(remote.is_remote());
        assert!(!remote.is_local());

        let host_cases = &[
            (
                "devbox/web-ui",
                Some("user@devbox.corp"),
                Some("work-cluster"),
                "/home/user/web-ui",
                "work-cluster",
                false,
            ),
            (
                "devbox/web-ui",
                Some("user@devbox.corp"),
                Some("  trimmed-alias  "),
                "/home/user/web-ui",
                "trimmed-alias",
                false,
            ),
            (
                "devbox/web-ui",
                Some("user@devbox.corp"),
                Some("   "),
                "/home/user/web-ui",
                "devbox",
                false,
            ),
            (
                "devbox/web-ui",
                Some("user@devbox.corp"),
                None,
                "/home/user/web-ui",
                "devbox",
                false,
            ),
            (
                "devbox/web-ui",
                Some("devbox"),
                None,
                "/home/user/web-ui",
                "devbox",
                false,
            ),
            (
                "192.168.1.50/api",
                Some("ubuntu@192.168.1.50"),
                None,
                "/srv/api",
                "192.168.1.50",
                false,
            ),
            ("web-ui", None, None, "/Users/dev/web-ui", "local", true),
            (
                "work/web-ui",
                None,
                None,
                "/Users/dev/work/web-ui",
                "local",
                true,
            ),
            (
                "work/web-ui",
                Some("   "),
                Some(""),
                "/Users/dev/work/web-ui",
                "local",
                true,
            ),
        ];

        for &(parcelle_name, host, host_alias, path, expected_host_key, expected_is_local) in
            host_cases
        {
            let cfg = ParcelleConfig {
                host: host.map(str::to_string),
                path: path.to_string(),
                repo: None,
                host_alias: host_alias.map(str::to_string),
            };
            let mut map = BTreeMap::new();
            map.insert(parcelle_name.to_string(), cfg);
            let stored = map.get(parcelle_name).unwrap();
            let hk = stored.host_key();
            assert_eq!(
                hk,
                HostKey::new(expected_host_key),
                "unexpected host_key for parcelle '{parcelle_name}'"
            );
            assert_eq!(hk.as_str(), expected_host_key);
            assert_eq!(hk.to_string(), expected_host_key);
            assert_eq!(hk.as_ref(), expected_host_key);
            assert_eq!(hk.is_local(), expected_is_local);
        }
        assert_eq!(HostKey::local().as_str(), "local");
        assert!(HostKey::local().is_local());

        let repo_cases: &[(Option<&str>, &str, &str, bool)] = &[
            (
                Some("github.com/owner/web-ui"),
                "/Users/dev/checkout-dir",
                "github.com/owner/web-ui",
                false,
            ),
            (
                Some("  gitlab.com/group/sub/api  "),
                "/srv/api",
                "gitlab.com/group/sub/api",
                false,
            ),
            (None, "/Users/dev/work/web-ui", "web-ui", true),
            (Some(""), "/home/user/projects/api/", "api", true),
            (Some("   "), "  ~/work/my-service  ", "my-service", true),
            (None, "/", "repo", true),
        ];

        for &(repo, path, expected_repo_key, expected_fallback) in repo_cases {
            let cfg = ParcelleConfig {
                host: None,
                path: path.to_string(),
                repo: repo.map(str::to_string),
                host_alias: None,
            };
            let rk = cfg.repo_key();
            assert_eq!(rk, RepoKey::new(expected_repo_key));
            assert_eq!(rk.as_str(), expected_repo_key);
            assert_eq!(rk.is_dirname_fallback(), expected_fallback);
        }
    }

    #[test]
    fn test_short_host_label_strips_user_and_domain_but_preserves_ip_literals() {
        assert_eq!(short_host_label("user@devbox.corp.example.com"), "devbox");
        assert_eq!(short_host_label("devbox.local"), "devbox");
        assert_eq!(short_host_label("devbox"), "devbox");
        assert_eq!(short_host_label("ubuntu@192.168.1.50"), "192.168.1.50");
        assert_eq!(short_host_label("10.0.0.1"), "10.0.0.1");
        assert_eq!(short_host_label("user@[::1]"), "[::1]");
    }

    #[test]
    fn test_derive_local_parcelle_name_handles_idempotent_replant_and_collision_fallback() {
        let mut existing = BTreeMap::new();
        let first_path = Path::new("/Users/dev/work/web-ui");

        let name1 = derive_local_parcelle_name(first_path, &existing).unwrap();
        assert_eq!(name1, "web-ui");
        existing.insert(name1, ParcelleConfig::local(first_path.to_string_lossy()));

        assert_eq!(
            derive_local_parcelle_name(first_path, &existing).unwrap(),
            "web-ui"
        );

        let second_path = Path::new("/Users/dev/personal/web-ui");
        let name2 = derive_local_parcelle_name(second_path, &existing).unwrap();
        assert_eq!(name2, "personal/web-ui");
        existing.insert(name2, ParcelleConfig::local(second_path.to_string_lossy()));

        assert_eq!(
            derive_local_parcelle_name(second_path, &existing).unwrap(),
            "personal/web-ui"
        );

        let third_path = Path::new("/Volumes/archive/personal/web-ui");
        let err = derive_local_parcelle_name(third_path, &existing).unwrap_err();
        assert!(
            err.to_string().contains("--name <name>"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_derive_remote_parcelle_name_formats_short_host_and_repo() {
        assert_eq!(
            derive_remote_parcelle_name("user@devbox.corp.example.com", "/home/user/web-ui")
                .unwrap(),
            "devbox/web-ui"
        );
        assert_eq!(
            derive_remote_parcelle_name("user@devbox.corp.example.com", "/home/user/web-ui/")
                .unwrap(),
            "devbox/web-ui"
        );
        assert_eq!(
            derive_remote_parcelle_name("devbox", "~/projects/web-ui").unwrap(),
            "devbox/web-ui"
        );
        assert_eq!(
            derive_remote_parcelle_name("ubuntu@192.168.1.50", "/srv/repos/api").unwrap(),
            "192.168.1.50/api"
        );
    }

    #[test]
    fn test_validate_tokens_reject_leading_dash_and_unsafe_characters() {
        assert!(validate_parcelle_token("-oProxyCommand=evil", "SSH host").is_err());
        assert!(validate_ssh_host("-oProxyCommand=evil").is_err());
        assert!(validate_ssh_host("user@-badhost").is_err());
        assert!(validate_ssh_host("user@").is_err());
        assert!(validate_ssh_host("@host").is_err());
        assert!(validate_ssh_host("host with space").is_err());

        assert!(validate_parcelle_name("-leading-dash").is_err());
        assert!(validate_parcelle_name("devbox/-repo").is_err());
        assert!(validate_parcelle_name("devbox:web-ui").is_err());
        assert!(validate_parcelle_name("../evil").is_err());
        assert!(validate_parcelle_name("devbox/..").is_err());
        assert!(validate_parcelle_name("devbox//web-ui").is_err());
        assert!(validate_parcelle_name("/web-ui").is_err());
        assert!(validate_parcelle_name("web-ui/").is_err());
        assert!(validate_parcelle_name("web\nui").is_err());

        assert!(validate_parcelle_name("web-ui").is_ok());
        assert!(validate_parcelle_name("devbox/web-ui").is_ok());
        assert!(validate_parcelle_name("devbox.1/web-ui.next").is_ok());
    }

    #[test]
    fn test_resolve_parcelle_follows_four_step_precedence_and_reports_ambiguity() {
        let empty = BTreeMap::new();
        let empty_err = resolve_parcelle(&empty, "prod").unwrap_err();
        assert_eq!(
            empty_err.to_string(),
            "Unknown parcelle 'prod'. Configure [parcelle.prod] with 'host' and 'path' in ~/.config/vignoble/config.toml."
        );

        let mut parcelles = BTreeMap::new();
        parcelles.insert(
            "devbox/web-ui".to_string(),
            ParcelleConfig {
                host: Some("user@devbox".to_string()),
                path: "/home/user/web-ui".to_string(),
                repo: Some("github.com/DataDog/web-ui".to_string()),
                host_alias: None,
            },
        );

        assert_eq!(
            resolve_parcelle(&parcelles, "web-ui").unwrap().0,
            "devbox/web-ui"
        );
        assert_eq!(
            resolve_parcelle(&parcelles, "devbox").unwrap().0,
            "devbox/web-ui"
        );
        assert_eq!(
            resolve_parcelle(&parcelles, "devbox/web-ui").unwrap().0,
            "devbox/web-ui"
        );

        parcelles.insert(
            "web-ui".to_string(),
            ParcelleConfig::local("/Users/dev/web-ui"),
        );
        assert_eq!(resolve_parcelle(&parcelles, "web-ui").unwrap().0, "web-ui");
        assert_eq!(
            resolve_parcelle(&parcelles, "devbox/web-ui").unwrap().0,
            "devbox/web-ui"
        );

        parcelles.remove("web-ui");
        parcelles.insert(
            "staging/web-ui".to_string(),
            ParcelleConfig::remote("user@staging", "/home/user/web-ui"),
        );
        let ambig_repo = resolve_parcelle(&parcelles, "web-ui").unwrap_err();
        assert!(
            ambig_repo
                .to_string()
                .contains("Ambiguous parcelle 'web-ui'")
                && ambig_repo
                    .to_string()
                    .contains("devbox/web-ui, staging/web-ui"),
            "unexpected error: {ambig_repo}"
        );

        parcelles.insert(
            "devbox/api".to_string(),
            ParcelleConfig {
                host: Some("user@devbox".to_string()),
                path: "/home/user/api".to_string(),
                repo: Some("github.com/DataDog/api".to_string()),
                host_alias: None,
            },
        );
        let ambig_host = resolve_parcelle(&parcelles, "devbox").unwrap_err();
        assert!(
            ambig_host
                .to_string()
                .contains("Ambiguous parcelle 'devbox'")
                && ambig_host
                    .to_string()
                    .contains("devbox/api:, devbox/web-ui:"),
            "unexpected error: {ambig_host}"
        );

        let web_ui_key = RepoKey::new("github.com/DataDog/web-ui");
        let api_key = RepoKey::new("github.com/DataDog/api");
        let other_key = RepoKey::new("github.com/DataDog/other");

        let resolved_in_repo =
            resolve_parcelle_in_repo(&parcelles, "devbox", None, None, Some(&web_ui_key)).unwrap();
        assert_eq!(resolved_in_repo.name, "devbox/web-ui");
        assert_eq!(resolved_in_repo.warning, None);

        let no_repo_match_err =
            resolve_parcelle_in_repo(&parcelles, "devbox", None, None, Some(&other_key))
                .unwrap_err();
        assert!(
            no_repo_match_err
                .to_string()
                .contains("Ambiguous parcelle 'devbox'")
                && no_repo_match_err
                    .to_string()
                    .contains("devbox/api:, devbox/web-ui:"),
            "unexpected error: {no_repo_match_err}"
        );

        parcelles.insert(
            "devbox/web-ui-2".to_string(),
            ParcelleConfig {
                host: Some("user@devbox".to_string()),
                path: "/home/user/web-ui-2".to_string(),
                repo: Some("github.com/DataDog/web-ui".to_string()),
                host_alias: None,
            },
        );
        let dup_repo_err =
            resolve_parcelle_in_repo(&parcelles, "devbox", None, None, Some(&web_ui_key))
                .unwrap_err();
        assert!(
            dup_repo_err
                .to_string()
                .contains("Ambiguous parcelle 'devbox'")
                && dup_repo_err
                    .to_string()
                    .contains("devbox/api:, devbox/web-ui:, devbox/web-ui-2:"),
            "unexpected error: {dup_repo_err}"
        );
        parcelles.remove("devbox/web-ui-2");

        let unknown = resolve_parcelle(&parcelles, "nonexistent").unwrap_err();
        assert_eq!(
            unknown.to_string(),
            "Unknown parcelle 'nonexistent'. Configured parcelles: devbox/api, devbox/web-ui, staging/web-ui"
        );

        // Single-parcelle host returns the parcelle and warns only when cwd_repo is known and differs.
        parcelles.remove("devbox/web-ui");
        let mismatch =
            resolve_parcelle_in_repo(&parcelles, "devbox", None, None, Some(&web_ui_key)).unwrap();
        assert_eq!(mismatch.name, "devbox/api");
        assert_eq!(
            mismatch.warning.as_deref(),
            Some("warning: devbox/api is github.com/DataDog/api, not the current repository github.com/DataDog/web-ui")
        );
        let matching_single =
            resolve_parcelle_in_repo(&parcelles, "devbox", None, None, Some(&api_key)).unwrap();
        assert_eq!(matching_single.name, "devbox/api");
        assert_eq!(matching_single.warning, None);
        let unknown_cwd_single =
            resolve_parcelle_in_repo(&parcelles, "devbox", None, None, None).unwrap();
        assert_eq!(unknown_cwd_single.name, "devbox/api");
        assert_eq!(unknown_cwd_single.warning, None);

        // Local parcelles resolve through the name-prefix fallback and never match '-P local'.
        let mut local_only = BTreeMap::new();
        local_only.insert(
            "work/web-ui".to_string(),
            ParcelleConfig::local("/Users/dev/work/web-ui"),
        );
        let prefix_fallback =
            resolve_parcelle_in_repo(&local_only, "work", None, None, Some(&api_key)).unwrap();
        assert_eq!(prefix_fallback.name, "work/web-ui");
        assert_eq!(prefix_fallback.warning, None);
        let local_keyword_err =
            resolve_parcelle_in_repo(&local_only, "local", None, None, Some(&web_ui_key))
                .unwrap_err();
        assert_eq!(
            local_keyword_err.to_string(),
            "Unknown parcelle 'local'. Configured parcelles: work/web-ui"
        );

        // Host alias matches and groups multiple entries sharing the same alias for disambiguation.
        let mut alias_parcelles = BTreeMap::new();
        alias_parcelles.insert(
            "devbox-7/web-ui".to_string(),
            ParcelleConfig {
                host: Some("user@devbox-7.corp".to_string()),
                path: "/srv/web-ui".to_string(),
                repo: Some("github.com/DataDog/web-ui".to_string()),
                host_alias: Some("box".to_string()),
            },
        );
        let single_alias =
            resolve_parcelle_in_repo(&alias_parcelles, "box", None, None, Some(&web_ui_key))
                .unwrap();
        assert_eq!(single_alias.name, "devbox-7/web-ui");
        assert_eq!(single_alias.warning, None);

        alias_parcelles.insert(
            "devbox-8/api".to_string(),
            ParcelleConfig {
                host: Some("admin@devbox-8.corp".to_string()),
                path: "/srv/api".to_string(),
                repo: Some("github.com/DataDog/api".to_string()),
                host_alias: Some("box".to_string()),
            },
        );
        let disambiguated_alias =
            resolve_parcelle_in_repo(&alias_parcelles, "box", None, None, Some(&api_key)).unwrap();
        assert_eq!(disambiguated_alias.name, "devbox-8/api");
        assert_eq!(disambiguated_alias.warning, None);

        let ambiguous_alias =
            resolve_parcelle_in_repo(&alias_parcelles, "box", None, None, None).unwrap_err();
        assert!(
            ambiguous_alias
                .to_string()
                .contains("Ambiguous parcelle 'box'")
                && ambiguous_alias
                    .to_string()
                    .contains("devbox-7/web-ui:, devbox-8/api:"),
            "unexpected error: {ambiguous_alias}"
        );
    }

    #[test]
    fn test_resolve_parcelle_matches_remote_host_path_and_disambiguates_same_host_basenames() {
        let mut parcelles = BTreeMap::new();
        parcelles.insert(
            "workspace-w-ouessant/web-ui".to_string(),
            ParcelleConfig::remote("user@workspace-w-ouessant", "/home/user/dd/web-ui"),
        );

        assert_eq!(
            resolve_parcelle(&parcelles, "workspace-w-ouessant:dd/web-ui")
                .unwrap()
                .0,
            "workspace-w-ouessant/web-ui"
        );
        assert_eq!(
            resolve_parcelle(&parcelles, "user@workspace-w-ouessant:/home/user/dd/web-ui")
                .unwrap()
                .0,
            "workspace-w-ouessant/web-ui"
        );
        assert_eq!(
            resolve_parcelle(&parcelles, "workspace-w-ouessant:~/dd/web-ui")
                .unwrap()
                .0,
            "workspace-w-ouessant/web-ui"
        );
        assert_eq!(
            resolve_parcelle(&parcelles, "workspace-w-ouessant:./dd/web-ui/")
                .unwrap()
                .0,
            "workspace-w-ouessant/web-ui"
        );
        assert_eq!(
            resolve_parcelle(&parcelles, "workspace-w-ouessant:~/symlinked/web-ui")
                .unwrap()
                .0,
            "workspace-w-ouessant/web-ui"
        );

        let mut multi = BTreeMap::new();
        multi.insert(
            "host/web-ui".to_string(),
            ParcelleConfig::remote("user@host", "/home/user/a/web-ui"),
        );
        multi.insert(
            "host/b-web-ui".to_string(),
            ParcelleConfig::remote("user@host", "/home/user/b/web-ui"),
        );

        assert_eq!(
            resolve_parcelle(&multi, "host:a/web-ui").unwrap().0,
            "host/web-ui"
        );
        assert_eq!(
            resolve_parcelle(&multi, "host:b/web-ui").unwrap().0,
            "host/b-web-ui"
        );
        assert_eq!(
            resolve_parcelle(&multi, "user@host:~/b/web-ui").unwrap().0,
            "host/b-web-ui"
        );

        let ambig = resolve_parcelle(&multi, "host:web-ui").unwrap_err();
        assert!(
            ambig
                .to_string()
                .contains("Ambiguous parcelle 'host:web-ui'")
                && ambig.to_string().contains("host/b-web-ui, host/web-ui"),
            "unexpected error: {ambig}"
        );
    }

    #[test]
    fn test_resolve_parcelle_matches_local_filesystem_paths_and_linked_worktrees() {
        let tmp = tempfile::tempdir().unwrap();
        let home_dir = tmp.path().join("home");
        let repo_dir = home_dir.join("work").join("web-ui");
        let subdir = repo_dir.join("packages").join("app");
        let linked_wt = tmp.path().join("worktrees").join("syrah");
        fs::create_dir_all(&subdir).unwrap();
        fs::create_dir_all(linked_wt.parent().unwrap()).unwrap();

        let run_git = |dir: &Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(dir)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {:?} failed", args);
        };
        run_git(&repo_dir, &["init", "-b", "main"]);
        run_git(&repo_dir, &["config", "user.email", "test@example.com"]);
        run_git(&repo_dir, &["config", "user.name", "Test User"]);
        run_git(&repo_dir, &["commit", "--allow-empty", "-m", "initial"]);
        run_git(
            &repo_dir,
            &[
                "worktree",
                "add",
                "--detach",
                linked_wt.to_str().unwrap(),
                "HEAD",
            ],
        );

        let canonical_repo = repo_dir.canonicalize().unwrap();
        let ctx = PathExpandContext::for_home(&home_dir);
        let mut parcelles = BTreeMap::new();
        parcelles.insert(
            "work/web-ui".to_string(),
            ParcelleConfig::local(canonical_repo.to_string_lossy().into_owned()),
        );

        assert_eq!(
            resolve_parcelle_with_context(&parcelles, ".", Some(&repo_dir), Some(&ctx))
                .unwrap()
                .0,
            "work/web-ui"
        );
        assert_eq!(
            resolve_parcelle_with_context(&parcelles, "..", Some(&subdir), Some(&ctx))
                .unwrap()
                .0,
            "work/web-ui"
        );
        assert_eq!(
            resolve_parcelle_with_context(
                &parcelles,
                "~/work/web-ui",
                Some(tmp.path()),
                Some(&ctx)
            )
            .unwrap()
            .0,
            "work/web-ui"
        );
        assert_eq!(
            resolve_parcelle_with_context(
                &parcelles,
                "./web-ui",
                Some(&home_dir.join("work")),
                Some(&ctx)
            )
            .unwrap()
            .0,
            "work/web-ui"
        );
        assert_eq!(
            resolve_parcelle_with_context(&parcelles, ".", Some(&linked_wt), Some(&ctx))
                .unwrap()
                .0,
            "work/web-ui"
        );
        assert_eq!(
            resolve_parcelle_with_context(
                &parcelles,
                linked_wt.to_str().unwrap(),
                Some(tmp.path()),
                Some(&ctx),
            )
            .unwrap()
            .0,
            "work/web-ui"
        );

        run_git(
            &repo_dir,
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/DataDog/origin-web-ui.git",
            ],
        );

        let mut planted_with_repo = BTreeMap::new();
        planted_with_repo.insert(
            "work/web-ui".to_string(),
            ParcelleConfig {
                host: None,
                path: "~/work/web-ui".to_string(),
                repo: Some("github.com/DataDog/configured-web-ui".to_string()),
                host_alias: None,
            },
        );
        assert_eq!(
            cwd_repo_key(&planted_with_repo, &repo_dir, Some(&ctx), false),
            Some(RepoKey::new("github.com/DataDog/configured-web-ui"))
        );
        assert_eq!(
            cwd_repo_key(&planted_with_repo, &linked_wt, Some(&ctx), false),
            Some(RepoKey::new("github.com/DataDog/configured-web-ui"))
        );
        assert_eq!(
            cwd_repo_key(&BTreeMap::new(), &repo_dir, Some(&ctx), false),
            Some(RepoKey::new("github.com/DataDog/origin-web-ui"))
        );

        run_git(&repo_dir, &["remote", "remove", "origin"]);
        assert_eq!(
            cwd_repo_key(&BTreeMap::new(), &repo_dir, Some(&ctx), false),
            Some(RepoKey::new("web-ui"))
        );
        assert_eq!(
            cwd_repo_key(&planted_with_repo, tmp.path(), Some(&ctx), false),
            None
        );
    }

    #[test]
    fn test_parse_parcelle_cep_target_splits_parcelle_and_optional_cep() {
        assert_eq!(parse_parcelle_cep_target("web-ui"), ("web-ui", None));
        assert_eq!(
            parse_parcelle_cep_target("devbox/web-ui:syrah"),
            ("devbox/web-ui", Some("syrah"))
        );
        assert_eq!(
            parse_parcelle_cep_target("web-ui:grenache"),
            ("web-ui", Some("grenache"))
        );
        assert_eq!(parse_parcelle_cep_target("web-ui:"), ("web-ui", None));
        assert_eq!(
            split_parcelle_cep_target("devbox:merlot"),
            ("devbox", Some("merlot"))
        );
    }

    #[test]
    fn test_default_parcelles_toml_path_respects_xdg_config_home() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = PathExpandContext::for_home(tmp.path());
        assert_eq!(
            default_parcelles_toml_path(&ctx),
            tmp.path().join(".config/vignoble/parcelles.toml")
        );

        let xdg_ctx = ctx.with_env("XDG_CONFIG_HOME", "~/custom-config");
        assert_eq!(
            default_parcelles_toml_path(&xdg_ctx),
            tmp.path().join("custom-config/vignoble/parcelles.toml")
        );
    }

    #[test]
    fn test_toml_edit_round_trip_quotes_slash_and_dot_keys_and_preserves_comments() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = PathExpandContext::for_home(tmp.path());
        let toml_path = default_parcelles_toml_path(&ctx);
        fs::create_dir_all(toml_path.parent().unwrap()).unwrap();
        fs::write(
            &toml_path,
            "# Managed parcelles registry\n[parcelle.\"local-repo\"]\n# Keep local comment\npath = \"~/repos/local-repo\"\n",
        )
        .unwrap();

        upsert_parcelle_in_toml_file(
            &toml_path,
            "devbox.1/web-ui.next",
            &ParcelleConfig::remote("user@devbox.1.example.com", "/home/user/web-ui.next"),
        )
        .unwrap();
        upsert_parcelle_in_toml_file(
            &toml_path,
            "web-ui",
            &ParcelleConfig::local("/Users/dev/web-ui"),
        )
        .unwrap();

        let written = fs::read_to_string(&toml_path).unwrap();
        assert!(
            written.contains("# Managed parcelles registry"),
            "expected top comment in:\n{written}"
        );
        assert!(
            written.contains("# Keep local comment"),
            "expected table comment in:\n{written}"
        );
        assert!(
            written.contains("[parcelle.\"devbox.1/web-ui.next\"]"),
            "expected quoted slash/dot key in:\n{written}"
        );
        assert!(
            written.contains("[parcelle.\"web-ui\"]"),
            "expected quoted simple key in:\n{written}"
        );
        assert!(
            !written.lines().any(|line| line.trim() == "[parcelle]"),
            "expected implicit parent table without bare [parcelle] header in:\n{written}"
        );

        let loaded = load_parcelles_from_toml_file(&toml_path, &ctx).unwrap();
        assert_eq!(loaded.len(), 3);
        assert_eq!(
            loaded.get("local-repo"),
            Some(&ParcelleConfig::local(
                tmp.path().join("repos/local-repo").to_string_lossy()
            ))
        );
        assert_eq!(
            loaded.get("devbox.1/web-ui.next"),
            Some(&ParcelleConfig::remote(
                "user@devbox.1.example.com",
                "/home/user/web-ui.next"
            ))
        );
        assert_eq!(
            loaded.get("web-ui"),
            Some(&ParcelleConfig::local("/Users/dev/web-ui"))
        );

        upsert_parcelle_in_toml_file(
            &toml_path,
            "devbox.1/web-ui.next",
            &ParcelleConfig::local("/Users/dev/web-ui.next"),
        )
        .unwrap();
        let after_update = load_parcelles_from_toml_file(&toml_path, &ctx).unwrap();
        assert_eq!(
            after_update.get("devbox.1/web-ui.next"),
            Some(&ParcelleConfig::local("/Users/dev/web-ui.next"))
        );

        assert!(remove_parcelle_from_toml_file(&toml_path, "devbox.1/web-ui.next").unwrap());
        assert!(!remove_parcelle_from_toml_file(&toml_path, "devbox.1/web-ui.next").unwrap());

        let after_remove = load_parcelles_from_toml_file(&toml_path, &ctx).unwrap();
        assert!(!after_remove.contains_key("devbox.1/web-ui.next"));
        assert!(after_remove.contains_key("local-repo"));
        assert!(after_remove.contains_key("web-ui"));

        // Verify no-op behavior when `set_parcelle_repo_in_toml_file` has no applicable updates.
        let untouched_path = tmp.path().join("untouched-parcelles.toml");
        set_parcelle_repo_in_toml_file::<&str>(&untouched_path, &[], false).unwrap();
        set_parcelle_repo_in_toml_file(&untouched_path, &[("web-ui", RepoKey::new("   "))], false)
            .unwrap();
        assert!(!untouched_path.exists());

        // Fixture with custom key ordering and comments for never-clobber and byte-equal preservation checks.
        let formatted_path = tmp.path().join("formatted-parcelles.toml");
        let initial_fixture = concat!(
            "# Top comment\n",
            "[parcelle.\"devbox/pinned\"]\n",
            "# Pinned comment\n",
            "host_alias = \"work-box\"\n",
            "repo = \"github.com/custom/pinned\"\n",
            "path = \"/srv/pinned\"\n",
            "host = \"user@devbox\"\n",
            "\n",
            "[parcelle.\"devbox/unfilled\"]\n",
            "# Unfilled comment\n",
            "path = \"/srv/unfilled\"\n",
            "host = \"user@devbox\"\n",
        );
        fs::write(&formatted_path, initial_fixture).unwrap();

        // Upserting `devbox/pinned` with a different `repo` leaves the existing `repo` and key order intact.
        upsert_parcelle_in_toml_file(
            &formatted_path,
            "devbox/pinned",
            &ParcelleConfig {
                host: Some("user@devbox".to_string()),
                path: "/srv/pinned".to_string(),
                repo: Some("github.com/other/clobber".to_string()),
                host_alias: Some("ignored-alias".to_string()),
            },
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(&formatted_path).unwrap(),
            initial_fixture
        );

        // `set_parcelle_repo_in_toml_file` with `force = false` on an already-set entry is a no-op.
        set_parcelle_repo_in_toml_file(
            &formatted_path,
            &[("devbox/pinned", RepoKey::new("github.com/other/clobber"))],
            false,
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(&formatted_path).unwrap(),
            initial_fixture
        );

        // Batched `set_parcelle_repo_in_toml_file(..., force = false)` skips `devbox/pinned`,
        // fills `devbox/unfilled`, and creates `[parcelle."static/from-config"]` with a quoted key.
        set_parcelle_repo_in_toml_file(
            &formatted_path,
            &[
                ("devbox/pinned", RepoKey::new("github.com/other/clobber")),
                (
                    "devbox/unfilled",
                    RepoKey::new("  github.com/owner/unfilled  "),
                ),
                (
                    "static/from-config",
                    RepoKey::new("github.com/owner/static"),
                ),
            ],
            false,
        )
        .unwrap();
        let after_batch = fs::read_to_string(&formatted_path).unwrap();
        let expected_after_batch = concat!(
            "# Top comment\n",
            "[parcelle.\"devbox/pinned\"]\n",
            "# Pinned comment\n",
            "host_alias = \"work-box\"\n",
            "repo = \"github.com/custom/pinned\"\n",
            "path = \"/srv/pinned\"\n",
            "host = \"user@devbox\"\n",
            "\n",
            "[parcelle.\"devbox/unfilled\"]\n",
            "# Unfilled comment\n",
            "path = \"/srv/unfilled\"\n",
            "host = \"user@devbox\"\n",
            "repo = \"github.com/owner/unfilled\"\n",
            "\n",
            "[parcelle.\"static/from-config\"]\n",
            "repo = \"github.com/owner/static\"\n",
        );
        assert_eq!(after_batch, expected_after_batch);

        // `force = true` overwrites an existing `repo` while keeping custom key order and comments.
        set_parcelle_repo_in_toml_file(
            &formatted_path,
            &[("devbox/pinned", RepoKey::new("github.com/forced/pinned"))],
            true,
        )
        .unwrap();
        let after_force = fs::read_to_string(&formatted_path).unwrap();
        assert_eq!(
            after_force,
            expected_after_batch.replace("github.com/custom/pinned", "github.com/forced/pinned")
        );
    }

    #[test]
    fn test_load_registered_parcelles_merges_parcelles_toml_over_static_config_toml() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = PathExpandContext::for_home(tmp.path());
        let cfg_dir = tmp.path().join(".config/vignoble");
        fs::create_dir_all(&cfg_dir).unwrap();

        fs::write(
            cfg_dir.join("config.toml"),
            r#"
[parcelle.static-box]
host = "user@static-box"
path = "~/remote/static-repo"
repo = "github.com/owner/static-repo"
host_alias = "static-primary"

[parcelle."shared/repo"]
host = "user@old-host"
path = "/srv/old-path"
repo = "github.com/owner/old-repo"
host_alias = "old-alias"

[parcelle."cleared/meta"]
host = "user@clear-box"
path = "/srv/clear-repo"
repo = "github.com/owner/clear-repo"
host_alias = "clear-alias"
"#,
        )
        .unwrap();

        let parcelles_path = default_parcelles_toml_path(&ctx);
        fs::write(
            &parcelles_path,
            r#"
[parcelle."shared/repo"]
host = "user@new-host"
path = "/srv/new-path"
repo = "  github.com/owner/new-repo  "
host_alias = "  new-alias  "

[parcelle."local-only"]
path = "~/local-only"

[parcelle."cleared/meta"]
repo = "   "
host_alias = ""
"#,
        )
        .unwrap();

        let merged = load_registered_parcelles(&ctx).unwrap();
        assert_eq!(
            merged.get("static-box"),
            Some(&ParcelleConfig {
                host: Some("user@static-box".to_string()),
                path: "~/remote/static-repo".to_string(),
                repo: Some("github.com/owner/static-repo".to_string()),
                host_alias: Some("static-primary".to_string()),
            })
        );
        assert_eq!(
            merged.get("shared/repo"),
            Some(&ParcelleConfig {
                host: Some("user@new-host".to_string()),
                path: "/srv/new-path".to_string(),
                repo: Some("github.com/owner/new-repo".to_string()),
                host_alias: Some("new-alias".to_string()),
            })
        );
        assert_eq!(
            merged.get("cleared/meta"),
            Some(&ParcelleConfig::remote("user@clear-box", "/srv/clear-repo"))
        );
        assert_eq!(
            merged.get("local-only"),
            Some(&ParcelleConfig::local(
                tmp.path().join("local-only").to_string_lossy()
            ))
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_upsert_parcelle_preserves_symlinked_parcelles_toml() {
        let tmp = tempfile::tempdir().unwrap();
        let dotfiles_target = tmp.path().join("dotfiles/parcelles.toml");
        fs::create_dir_all(dotfiles_target.parent().unwrap()).unwrap();
        fs::write(&dotfiles_target, "# Dotfiles header\n").unwrap();

        let symlink_path = tmp.path().join(".config/vignoble/parcelles.toml");
        fs::create_dir_all(symlink_path.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&dotfiles_target, &symlink_path).unwrap();

        upsert_parcelle_in_toml_file(
            &symlink_path,
            "devbox/web-ui",
            &ParcelleConfig::remote("user@devbox", "/home/user/web-ui"),
        )
        .unwrap();

        assert!(
            fs::symlink_metadata(&symlink_path)
                .unwrap()
                .file_type()
                .is_symlink(),
            "expected symlink to remain a symlink after upsert"
        );
        let target_contents = fs::read_to_string(&dotfiles_target).unwrap();
        assert!(target_contents.contains("# Dotfiles header"));
        assert!(target_contents.contains("[parcelle.\"devbox/web-ui\"]"));

        let dangling_target = tmp.path().join("dotfiles/dangling-parcelles.toml");
        let dangling_symlink = tmp.path().join(".config/vignoble/dangling.toml");
        std::os::unix::fs::symlink("../../dotfiles/dangling-parcelles.toml", &dangling_symlink)
            .unwrap();

        upsert_parcelle_in_toml_file(
            &dangling_symlink,
            "web-ui",
            &ParcelleConfig::local("/Users/dev/web-ui"),
        )
        .unwrap();
        assert!(
            fs::symlink_metadata(&dangling_symlink)
                .unwrap()
                .file_type()
                .is_symlink(),
            "expected dangling symlink to remain a symlink after first upsert"
        );
        assert!(fs::read_to_string(&dangling_target)
            .unwrap()
            .contains("[parcelle.\"web-ui\"]"));
    }

    #[test]
    fn test_apply_partial_parcelles_handles_field_level_overrides_and_missing_path() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = PathExpandContext::for_home(tmp.path());
        let mut parcelles = BTreeMap::new();
        parcelles.insert(
            "devbox/web-ui".to_string(),
            ParcelleConfig {
                host: Some("user@devbox".to_string()),
                path: "~/remote-repo".to_string(),
                repo: Some("github.com/owner/web-ui".to_string()),
                host_alias: Some("work-box".to_string()),
            },
        );
        parcelles.insert(
            "keep/meta".to_string(),
            ParcelleConfig {
                host: Some("user@keep".to_string()),
                path: "/srv/keep".to_string(),
                repo: Some("github.com/owner/keep".to_string()),
                host_alias: Some("keep-alias".to_string()),
            },
        );

        let mut partial = BTreeMap::new();
        partial.insert(
            "devbox/web-ui".to_string(),
            PartialParcelleConfig {
                host: Some(String::new()),
                path: None,
                repo: Some("   ".to_string()),
                host_alias: Some(String::new()),
            },
        );
        partial.insert(
            "keep/meta".to_string(),
            PartialParcelleConfig {
                host: None,
                path: Some("/srv/keep-v2".to_string()),
                repo: None,
                host_alias: None,
            },
        );
        partial.insert(
            "initial/trimmed".to_string(),
            PartialParcelleConfig {
                host: Some(" user@init ".to_string()),
                path: Some(" /srv/init ".to_string()),
                repo: Some(" github.com/owner/init ".to_string()),
                host_alias: Some(" init-box ".to_string()),
            },
        );
        partial.insert(
            "initial/blank-meta".to_string(),
            PartialParcelleConfig {
                host: Some("   ".to_string()),
                path: Some("~/blank-meta".to_string()),
                repo: Some("  ".to_string()),
                host_alias: Some(String::new()),
            },
        );
        partial.insert(
            "incomplete".to_string(),
            PartialParcelleConfig {
                host: Some("user@host".to_string()),
                path: None,
                repo: Some("github.com/owner/incomplete".to_string()),
                host_alias: Some("incomplete-box".to_string()),
            },
        );

        apply_partial_parcelles(&mut parcelles, partial, &ctx);

        assert_eq!(
            parcelles.get("devbox/web-ui"),
            Some(&ParcelleConfig::local(
                tmp.path().join("remote-repo").to_string_lossy()
            ))
        );
        assert_eq!(
            parcelles.get("keep/meta"),
            Some(&ParcelleConfig {
                host: Some("user@keep".to_string()),
                path: "/srv/keep-v2".to_string(),
                repo: Some("github.com/owner/keep".to_string()),
                host_alias: Some("keep-alias".to_string()),
            })
        );
        assert_eq!(
            parcelles.get("initial/trimmed"),
            Some(&ParcelleConfig {
                host: Some("user@init".to_string()),
                path: "/srv/init".to_string(),
                repo: Some("github.com/owner/init".to_string()),
                host_alias: Some("init-box".to_string()),
            })
        );
        assert_eq!(
            parcelles.get("initial/blank-meta"),
            Some(&ParcelleConfig::local(
                tmp.path().join("blank-meta").to_string_lossy()
            ))
        );
        assert!(!parcelles.contains_key("incomplete"));
    }

    #[test]
    fn test_normalize_registered_local_paths_expands_tilde_before_canonicalizing() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let existing_repo = home.join("work/web-ui");
        fs::create_dir_all(&existing_repo).unwrap();
        let canonical_existing = existing_repo.canonicalize().unwrap();

        let ctx = PathExpandContext::for_home(&home);
        let mut registered = BTreeMap::new();
        registered.insert(
            "work/web-ui".to_string(),
            ParcelleConfig::local("~/work/web-ui"),
        );
        registered.insert(
            "missing/repo".to_string(),
            ParcelleConfig::local("~/missing/repo"),
        );
        registered.insert(
            "devbox/remote".to_string(),
            ParcelleConfig::remote("user@devbox", "~/remote/repo"),
        );

        let normalized = normalize_registered_local_paths(&registered, &ctx);
        assert_eq!(
            normalized.get("work/web-ui"),
            Some(&ParcelleConfig::local(
                canonical_existing.to_string_lossy().into_owned()
            ))
        );
        assert_eq!(
            normalized.get("missing/repo"),
            Some(&ParcelleConfig::local(
                home.join("missing/repo").to_string_lossy().into_owned()
            ))
        );
        assert_eq!(
            normalized.get("devbox/remote"),
            Some(&ParcelleConfig::remote("user@devbox", "~/remote/repo"))
        );
    }

    #[test]
    fn test_infer_and_find_local_parcelle_name_match_tilde_canonical_and_synthetic_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let existing_repo = home.join("work/web-ui");
        fs::create_dir_all(&existing_repo).unwrap();
        let canonical_existing = existing_repo.canonicalize().unwrap();
        let synthetic_repo = home.join("synthetic/repo");

        let ctx = PathExpandContext::for_home(&home);
        let parcelles_path = default_parcelles_toml_path(&ctx);
        upsert_parcelle_in_toml_file(
            &parcelles_path,
            "work/web-ui",
            &ParcelleConfig::local("~/work/web-ui"),
        )
        .unwrap();
        upsert_parcelle_in_toml_file(
            &parcelles_path,
            "synthetic/repo",
            &ParcelleConfig::local("~/synthetic/repo"),
        )
        .unwrap();
        upsert_parcelle_in_toml_file(
            &parcelles_path,
            "devbox/api",
            &ParcelleConfig::remote("user@devbox", "/srv/api"),
        )
        .unwrap();

        assert_eq!(
            infer_local_parcelle_name(&existing_repo, &ctx).as_deref(),
            Some("work/web-ui")
        );
        assert_eq!(
            infer_local_parcelle_name(&canonical_existing, &ctx).as_deref(),
            Some("work/web-ui")
        );
        assert_eq!(
            infer_local_parcelle_name(&synthetic_repo, &ctx).as_deref(),
            Some("synthetic/repo")
        );
        assert_eq!(
            infer_local_parcelle_name(&home.join("unregistered"), &ctx),
            None
        );

        let registered = load_registered_parcelles(&ctx).unwrap();
        let normalized = normalize_registered_local_paths(&registered, &ctx);
        assert_eq!(
            find_local_parcelle_name(&normalized, &existing_repo).as_deref(),
            Some("work/web-ui")
        );
        assert_eq!(
            find_local_parcelle_name(&normalized, &canonical_existing).as_deref(),
            Some("work/web-ui")
        );
        assert_eq!(
            find_local_parcelle_name(&normalized, &synthetic_repo).as_deref(),
            Some("synthetic/repo")
        );
    }

    #[test]
    fn test_writable_parcelles_toml_path_returns_highest_precedence_existing_or_default() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let ctx = PathExpandContext::for_home(&home);
        let home_parcelles = home.join(".config/vignoble/parcelles.toml");

        assert_eq!(writable_parcelles_toml_path(&ctx), home_parcelles);

        let xdg_ctx = ctx.with_env("XDG_CONFIG_HOME", "~/custom-xdg");
        let xdg_parcelles = home.join("custom-xdg/vignoble/parcelles.toml");
        assert_eq!(writable_parcelles_toml_path(&xdg_ctx), xdg_parcelles);

        fs::create_dir_all(home_parcelles.parent().unwrap()).unwrap();
        fs::write(&home_parcelles, "").unwrap();
        assert_eq!(writable_parcelles_toml_path(&xdg_ctx), home_parcelles);

        fs::create_dir_all(xdg_parcelles.parent().unwrap()).unwrap();
        fs::write(&xdg_parcelles, "").unwrap();
        assert_eq!(writable_parcelles_toml_path(&xdg_ctx), xdg_parcelles);
    }

    #[test]
    fn test_complete_parcelle_input_and_try_parse_internal_complete_parcelles() {
        let mut parcelles = BTreeMap::new();
        parcelles.insert("dd-source".to_string(), ParcelleConfig::local("/work/dd"));
        parcelles.insert("web-ui".to_string(), ParcelleConfig::local("/work/web-ui"));
        parcelles.insert(
            "devbox/api".to_string(),
            ParcelleConfig::remote("user@devbox", "/srv/api"),
        );
        parcelles.insert(
            "devbox/shared".to_string(),
            ParcelleConfig::remote("user@devbox", "/srv/shared"),
        );
        parcelles.insert(
            "staging/shared".to_string(),
            ParcelleConfig::remote("user@staging", "/srv/shared"),
        );

        assert_eq!(
            complete_parcelle_input(&parcelles, "", None, None),
            vec![
                "dd-source".to_string(),
                "devbox/api".to_string(),
                "devbox/shared".to_string(),
                "staging/shared".to_string(),
                "web-ui".to_string()
            ]
        );
        assert_eq!(
            complete_parcelle_input(&parcelles, "web", None, None),
            vec!["web-ui".to_string()]
        );
        assert_eq!(
            complete_parcelle_input(&parcelles, "devbox/", None, None),
            vec!["devbox/api".to_string(), "devbox/shared".to_string()]
        );
        // Unambiguous short name ("api" from "devbox/api") completes when typing a non-empty prefix without '/'.
        assert_eq!(
            complete_parcelle_input(&parcelles, "ap", None, None),
            vec!["api".to_string()]
        );
        // Ambiguous short name ("shared" appears in both devbox/shared and staging/shared) is not offered.
        assert!(complete_parcelle_input(&parcelles, "sha", None, None).is_empty());
        // Remote parcelle with ':' returns empty when no ControlMaster socket is live.
        assert!(complete_parcelle_input(&parcelles, "devbox/api:", None, None).is_empty());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let tmp = tempfile::tempdir().unwrap();
            let mode_file = tmp.path().join("ssh-mode.txt");
            let log_file = tmp.path().join("ssh-argv.log");
            let pid_file = tmp.path().join("ssh-child.pid");
            let fake_ssh = tmp.path().join("fake-ssh");
            fs::write(
                &fake_ssh,
                format!(
                    concat!(
                        "#!/bin/sh\n",
                        "printf '%s\\n' \"$*\" >> '{}'\n",
                        "mode=$(cat '{}' 2>/dev/null || echo 'closed')\n",
                        "case \"$*\" in\n",
                        "  *\"-O check\"*)\n",
                        "    if [ \"$mode\" = \"closed\" ]; then\n",
                        "      exit 255\n",
                        "    fi\n",
                        "    exit 0\n",
                        "    ;;\n",
                        "  *)\n",
                        "    if [ \"$mode\" = \"timeout\" ]; then\n",
                        "      printf '%s\\n' \"$$\" > '{}'\n",
                        "      exec sleep 2\n",
                        "    elif [ \"$mode\" = \"live\" ]; then\n",
                        "      printf 'worktree /home/user/worktrees/web-ui/main\\nHEAD 1111111111111111111111111111111111111111\\nbranch refs/heads/main\\n\\nworktree /home/user/worktrees/web-ui/feature-x\\nHEAD 2222222222222222222222222222222222222222\\nbranch refs/heads/feature-x\\n\\n'\n",
                        "      exit 0\n",
                        "    fi\n",
                        "    exit 1\n",
                        "    ;;\n",
                        "esac\n"
                    ),
                    log_file.display(),
                    mode_file.display(),
                    pid_file.display()
                ),
            )
            .unwrap();
            let mut perms = fs::metadata(&fake_ssh).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&fake_ssh, perms).unwrap();

            let mut remote_parcelles = BTreeMap::new();
            remote_parcelles.insert(
                "devbox/web-ui".to_string(),
                ParcelleConfig::remote("user@devbox", "~/projects/web-ui"),
            );

            // 1. No live socket, no remote command.
            fs::write(&mode_file, "closed").unwrap();
            let _ = fs::remove_file(&log_file);
            let closed_candidates = complete_parcelle_input_with_ssh(
                &remote_parcelles,
                "devbox/web-ui:",
                None,
                None,
                Some(&fake_ssh),
                Some(tmp.path()),
                Duration::from_millis(300),
            );
            assert!(closed_candidates.is_empty());
            let closed_log = fs::read_to_string(&log_file).unwrap();
            let closed_lines: Vec<&str> = closed_log.lines().collect();
            assert_eq!(closed_lines.len(), 1);
            assert!(closed_lines[0].contains("-O check"));
            assert!(closed_lines[0].contains("BatchMode=yes"));
            assert!(!closed_lines[0].contains("git worktree list"));

            // 2. Hard timeout kills the hanging remote child process.
            fs::write(&mode_file, "timeout").unwrap();
            let _ = fs::remove_file(&log_file);
            let _ = fs::remove_file(&pid_file);
            let timeout_start = Instant::now();
            let timeout_candidates = complete_parcelle_input_with_ssh(
                &remote_parcelles,
                "devbox/web-ui:",
                None,
                None,
                Some(&fake_ssh),
                Some(tmp.path()),
                Duration::from_millis(150),
            );
            assert!(timeout_candidates.is_empty());
            assert!(timeout_start.elapsed() < Duration::from_millis(500));
            let pid: u32 = fs::read_to_string(&pid_file)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            assert!(!crate::is_pid_alive(pid));

            // 3. Never prompts & live completion filters by prefix.
            fs::write(&mode_file, "live").unwrap();
            let _ = fs::remove_file(&log_file);
            let all_remote_candidates = complete_parcelle_input_with_ssh(
                &remote_parcelles,
                "devbox/web-ui:",
                None,
                None,
                Some(&fake_ssh),
                Some(tmp.path()),
                Duration::from_millis(300),
            );
            assert_eq!(
                all_remote_candidates,
                vec![
                    "devbox/web-ui:feature-x".to_string(),
                    "devbox/web-ui:main".to_string()
                ]
            );
            let live_log = fs::read_to_string(&log_file).unwrap();
            let live_lines: Vec<&str> = live_log.lines().collect();
            assert_eq!(live_lines.len(), 2);
            assert!(live_lines.iter().all(|line| line.contains("BatchMode=yes")));
            assert!(live_lines[0].contains("-O check"));
            assert!(live_lines[1].contains("git worktree list --porcelain"));

            let filtered_remote_candidates = complete_parcelle_input_with_ssh(
                &remote_parcelles,
                "devbox/web-ui:f",
                None,
                None,
                Some(&fake_ssh),
                Some(tmp.path()),
                Duration::from_millis(300),
            );
            assert_eq!(
                filtered_remote_candidates,
                vec!["devbox/web-ui:feature-x".to_string()]
            );

            // 4. Multi-parcelle host `<host>:<cep>` completion disambiguates via `cwd` repository key.
            let local_web_ui = tmp.path().join("local-web-ui");
            fs::create_dir_all(&local_web_ui).unwrap();
            let local_web_ui = local_web_ui.canonicalize().unwrap();
            assert!(std::process::Command::new("git")
                .args(["init", "-b", "main"])
                .current_dir(&local_web_ui)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .status()
                .unwrap()
                .success());
            remote_parcelles.insert(
                "devbox/web-ui".to_string(),
                ParcelleConfig {
                    host: Some("user@devbox".to_string()),
                    path: "~/projects/web-ui".to_string(),
                    repo: Some("github.com/DataDog/web-ui".to_string()),
                    host_alias: None,
                },
            );
            remote_parcelles.insert(
                "devbox/api".to_string(),
                ParcelleConfig {
                    host: Some("user@devbox".to_string()),
                    path: "~/projects/api".to_string(),
                    repo: Some("github.com/DataDog/api".to_string()),
                    host_alias: None,
                },
            );
            remote_parcelles.insert(
                "web-ui".to_string(),
                ParcelleConfig {
                    host: None,
                    path: local_web_ui.to_string_lossy().into_owned(),
                    repo: Some("github.com/DataDog/web-ui".to_string()),
                    host_alias: None,
                },
            );
            assert!(complete_parcelle_input_with_ssh(
                &remote_parcelles,
                "devbox:",
                None,
                None,
                Some(&fake_ssh),
                Some(tmp.path()),
                Duration::from_millis(300),
            )
            .is_empty());
            let host_disambiguated = complete_parcelle_input_with_ssh(
                &remote_parcelles,
                "devbox:f",
                Some(&local_web_ui),
                None,
                Some(&fake_ssh),
                Some(tmp.path()),
                Duration::from_millis(300),
            );
            assert_eq!(host_disambiguated, vec!["devbox:feature-x".to_string()]);
        }

        let to_os =
            |items: &[&str]| -> Vec<OsString> { items.iter().map(OsString::from).collect() };
        assert_eq!(
            try_parse_internal_complete_parcelles(&to_os(&["vignoble", "complete-parcelles"])),
            Some(String::new())
        );
        assert_eq!(
            try_parse_internal_complete_parcelles(&to_os(&[
                "saisonnier",
                "complete-parcelles",
                "--",
                "web"
            ])),
            Some("web".to_string())
        );
        assert!(try_parse_internal_complete_parcelles(&to_os(&["vignoble", "list"])).is_none());
    }
}
