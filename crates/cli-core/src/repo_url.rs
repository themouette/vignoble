use crate::parcelle::has_explicit_local_prefix;
use git_core::GitRunner;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::Path;

/// Canonical repository identifier (`<host>/<path>`) or a directory-name fallback without `/`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RepoKey(pub String);

impl RepoKey {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn dirname_fallback(path: &Path) -> Self {
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.contains('/'))
            .unwrap_or("repo");
        Self(name.to_string())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_dirname_fallback(&self) -> bool {
        !self.0.contains('/')
    }
}

impl fmt::Display for RepoKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for RepoKey {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

fn is_valid_host(host: &str) -> bool {
    !host.is_empty()
        && host != "."
        && host != ".."
        && !host.starts_with('.')
        && !host.ends_with('.')
        && !host.contains("..")
        && !host.chars().any(|c| {
            c.is_whitespace() || c.is_control() || matches!(c, '/' | '\\' | ':' | '@' | '?' | '#')
        })
}

fn is_valid_url_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && !segment
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '/' | '\\' | '?' | '#'))
}

/// Normalize a remote git URL into `<lowercase-host>/<path>`.
/// Return `None` for local filesystem paths and `file://` remotes.
pub fn normalize_repo_url(remote_url: &str) -> Option<RepoKey> {
    let trimmed = remote_url.trim();
    if trimmed.is_empty()
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
        || has_explicit_local_prefix(trimmed)
    {
        return None;
    }

    let (raw_host, raw_path) = if let Some((scheme, rest)) = trimmed.split_once("://") {
        let scheme_lower = scheme.to_ascii_lowercase();
        if !matches!(
            scheme_lower.as_str(),
            "https" | "http" | "ssh" | "git+ssh" | "git"
        ) {
            return None;
        }
        let (authority, after_host) = rest.split_once('/')?;
        let host_port = match authority.rsplit_once('@') {
            Some((user_info, hp)) => {
                if user_info.is_empty() {
                    return None;
                }
                hp
            }
            None => authority,
        };
        let host = match host_port.split_once(':') {
            Some((h, port)) => {
                if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                h
            }
            None => host_port,
        };
        (host, after_host)
    } else if let Some((before_colon, after_colon)) = trimmed.split_once(':') {
        if before_colon.contains('/') || before_colon.contains('\\') {
            return None;
        }
        let host = match before_colon.rsplit_once('@') {
            Some((user, h)) => {
                if user.is_empty() {
                    return None;
                }
                h
            }
            None => before_colon,
        };
        (host, after_colon)
    } else {
        return None;
    };

    if !is_valid_host(raw_host) {
        return None;
    }

    let mut host_lower = raw_host.to_ascii_lowercase();
    if host_lower == "www.github.com" {
        host_lower = "github.com".to_string();
    }

    let cleaned_path = raw_path.trim_matches('/');
    if cleaned_path.is_empty() {
        return None;
    }

    let mut segments: Vec<&str> = cleaned_path.split('/').collect();
    let last = segments.last_mut()?;
    *last = last
        .strip_suffix(".git")
        .or_else(|| last.strip_suffix(".GIT"))
        .unwrap_or(last);

    if segments.is_empty() || !segments.iter().all(|seg| is_valid_url_segment(seg)) {
        return None;
    }

    Some(RepoKey(format!("{}/{}", host_lower, segments.join("/"))))
}

/// Resolve the repository key from the `origin` remote URL or the directory name of `repo_root`.
pub fn resolve_origin_repo_key(git: &GitRunner, repo_root: &Path) -> RepoKey {
    git.git(&["remote", "get-url", "origin"])
        .ok()
        .and_then(|url| normalize_repo_url(&url))
        .unwrap_or_else(|| RepoKey::dirname_fallback(repo_root))
}
