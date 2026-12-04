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

/// Return true when `segment` is a valid GitHub owner or repository name.
pub fn is_valid_github_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
}

/// Parse a GitHub remote URL into its `(owner, repo)` segments.
pub fn parse_github_owner_repo(remote_url: &str) -> Option<(String, String)> {
    let key = normalize_repo_url(remote_url)?;
    let rest = key.as_str().strip_prefix("github.com/")?;
    let (owner, repo) = rest.split_once('/')?;
    if repo.contains('/') || !is_valid_github_segment(owner) || !is_valid_github_segment(repo) {
        return None;
    }
    Some((owner.to_string(), repo.to_string()))
}

/// Resolve the GitHub `(owner, repo)` tuple from the `origin` remote URL.
pub fn resolve_origin_github_repo(git: &GitRunner) -> Option<(String, String)> {
    let url = git.git(&["remote", "get-url", "origin"]).ok()?;
    parse_github_owner_repo(&url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;

    #[test]
    fn test_normalize_repo_url_equivalence_and_local_rejection() {
        let cases: &[(&str, Option<&str>)] = &[
            (
                "https://github.com/owner/repo.git",
                Some("github.com/owner/repo"),
            ),
            (
                "https://GitHub.com/owner/repo/",
                Some("github.com/owner/repo"),
            ),
            (
                "git@github.com:owner/repo.git",
                Some("github.com/owner/repo"),
            ),
            (
                "ssh://git@github.com:22/owner/repo",
                Some("github.com/owner/repo"),
            ),
            (
                "git+ssh://git@github.com/owner/repo.git",
                Some("github.com/owner/repo"),
            ),
            (
                "https://www.github.com/owner/repo",
                Some("github.com/owner/repo"),
            ),
            (
                "http://github.com/owner/repo.git",
                Some("github.com/owner/repo"),
            ),
            (
                "git://github.com/owner/repo.git",
                Some("github.com/owner/repo"),
            ),
            (
                "https://user:token@github.com/owner/repo.git",
                Some("github.com/owner/repo"),
            ),
            (
                "https://github.com/owner/repo.GIT/",
                Some("github.com/owner/repo"),
            ),
            (
                "git@WWW.GITHUB.COM:owner/repo.git/",
                Some("github.com/owner/repo"),
            ),
            (
                "git@github.com:Owner/Repo.git",
                Some("github.com/Owner/Repo"),
            ),
            (
                "https://gitlab.com/group/sub/name.git",
                Some("gitlab.com/group/sub/name"),
            ),
            (
                "git@gitlab.com:group/sub/name.git",
                Some("gitlab.com/group/sub/name"),
            ),
            (
                "https://git.corp.example/team/svc",
                Some("git.corp.example/team/svc"),
            ),
            (
                "ssh://deploy@git.corp.example:2222/team/svc.git",
                Some("git.corp.example/team/svc"),
            ),
            ("git@git.corp.example:svc.git", Some("git.corp.example/svc")),
            ("", None),
            ("   ", None),
            ("/srv/git/repo.git", None),
            ("../repo", None),
            ("./local:colon/repo", None),
            ("local/colon:repo", None),
            ("~/repo.git", None),
            ("C:/Users/dev/repo.git", None),
            ("C:\\Users\\dev\\repo.git", None),
            ("file:///srv/git/repo.git", None),
            ("file://localhost/srv/git/repo.git", None),
            ("ftp://github.com/owner/repo.git", None),
            ("https://github.com", None),
            ("https://github.com/", None),
            ("https://github.com/.git", None),
            ("https://github.com/owner/.git", None),
            ("https://github.com/owner/..", None),
            ("https://github.com/owner/.", None),
            ("https://github.com/owner//repo.git", None),
            ("https://@github.com/owner/repo.git", None),
            ("@github.com:owner/repo.git", None),
            ("ssh://git@github.com:notaport/owner/repo.git", None),
        ];

        for &(input, expected) in cases {
            let actual = normalize_repo_url(input);
            assert_eq!(
                actual.as_ref().map(RepoKey::as_str),
                expected,
                "unexpected result for input {input:?}"
            );
            if let Some(key) = actual {
                assert!(
                    !key.is_dirname_fallback(),
                    "URL-derived key must not be dirname fallback: {key}"
                );
                assert!(key.as_str().contains('/'));
                assert_eq!(key.to_string(), expected.unwrap());
                assert_eq!(key.as_ref(), expected.unwrap());
            }
        }
    }

    #[test]
    fn test_parse_github_owner_repo() {
        let cases: &[(&str, Option<(&str, &str)>)] = &[
            (
                "git@github.com:TheMouette/Vignoble.git",
                Some(("TheMouette", "Vignoble")),
            ),
            (
                "https://github.com/themouette/vignoble.git/",
                Some(("themouette", "vignoble")),
            ),
            (
                "ssh://git@github.com/themouette/vignoble",
                Some(("themouette", "vignoble")),
            ),
            (
                "https://www.GitHub.com/Owner/Repo.GIT/",
                Some(("Owner", "Repo")),
            ),
            (
                "https://user:token@github.com/owner/repo.git",
                Some(("owner", "repo")),
            ),
            (
                "git+ssh://git@github.com:22/owner/repo.git",
                Some(("owner", "repo")),
            ),
            ("https://gitlab.com/themouette/vignoble.git", None),
            ("https://gitlab.com/group/sub/name.git", None),
            ("https://github.com/group/sub/name.git", None),
            ("https://github.com/only-owner", None),
            ("https://git.corp.example/team/svc.git", None),
            ("https://github.com/owner/bad$repo.git", None),
            ("/tmp/local/repo.git", None),
            ("file:///srv/git/repo.git", None),
        ];

        for &(input, expected) in cases {
            let expected_owned = expected.map(|(o, r)| (o.to_string(), r.to_string()));
            assert_eq!(
                parse_github_owner_repo(input),
                expected_owned,
                "unexpected github owner/repo for {input:?}"
            );
        }
    }

    #[test]
    fn test_resolve_origin_repo_key_and_github_repo_fallback() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_dir = tmp.path().join("my-checkout");
        fs::create_dir_all(&repo_dir).unwrap();

        let run_git = |args: &[&str]| {
            let out = Command::new("git")
                .args(args)
                .current_dir(&repo_dir)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {:?} failed", args);
        };
        run_git(&["init", "-b", "main"]);
        let git = GitRunner::new(&repo_dir, false);

        let fallback_key = resolve_origin_repo_key(&git, &repo_dir);
        assert_eq!(fallback_key, RepoKey::new("my-checkout"));
        assert!(fallback_key.is_dirname_fallback());
        assert!(!fallback_key.as_str().contains('/'));
        assert_eq!(resolve_origin_github_repo(&git), None);

        run_git(&["remote", "add", "origin", "/srv/git/repo.git"]);
        let local_origin_key = resolve_origin_repo_key(&git, &repo_dir);
        assert_eq!(local_origin_key, RepoKey::new("my-checkout"));
        assert!(local_origin_key.is_dirname_fallback());
        assert_eq!(resolve_origin_github_repo(&git), None);

        run_git(&["remote", "set-url", "origin", "file:///srv/git/repo.git"]);
        let file_origin_key = resolve_origin_repo_key(&git, &repo_dir);
        assert_eq!(file_origin_key, RepoKey::new("my-checkout"));
        assert!(file_origin_key.is_dirname_fallback());
        assert_eq!(resolve_origin_github_repo(&git), None);

        run_git(&[
            "remote",
            "set-url",
            "origin",
            "https://gitlab.com/group/sub/name.git",
        ]);
        let gitlab_key = resolve_origin_repo_key(&git, &repo_dir);
        assert_eq!(gitlab_key, RepoKey::new("gitlab.com/group/sub/name"));
        assert!(!gitlab_key.is_dirname_fallback());
        assert!(gitlab_key.as_str().contains('/'));
        assert_eq!(resolve_origin_github_repo(&git), None);

        run_git(&[
            "remote",
            "set-url",
            "origin",
            "git@github.com:TheMouette/Vignoble.git",
        ]);
        let github_key = resolve_origin_repo_key(&git, &repo_dir);
        assert_eq!(github_key, RepoKey::new("github.com/TheMouette/Vignoble"));
        assert!(!github_key.is_dirname_fallback());
        assert!(github_key.as_str().contains('/'));
        assert_eq!(
            resolve_origin_github_repo(&git),
            Some(("TheMouette".to_string(), "Vignoble".to_string()))
        );

        let root_fallback = RepoKey::dirname_fallback(Path::new("/"));
        assert_eq!(root_fallback, RepoKey::new("repo"));
        assert!(root_fallback.is_dirname_fallback());
    }
}
