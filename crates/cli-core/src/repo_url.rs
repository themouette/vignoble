use crate::parcelle::{has_explicit_local_prefix, validate_ssh_host};
use git_core::GitRunner;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};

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

fn fold_github_host(host_lower: &str) -> &str {
    match host_lower {
        "www.github.com" | "ssh.github.com" => "github.com",
        other => other,
    }
}

fn is_loopback_host(host: &str) -> bool {
    let unbracketed = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    unbracketed.eq_ignore_ascii_case("localhost")
        || unbracketed == "::1"
        || unbracketed.starts_with("127.")
        || unbracketed
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

type SshHostCacheKey = (Option<PathBuf>, String);

fn ssh_host_cache() -> &'static Mutex<HashMap<SshHostCacheKey, String>> {
    static CACHE: OnceLock<Mutex<HashMap<SshHostCacheKey, String>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn resolve_ssh_hostname(host_lower: &str, ssh_program: Option<&Path>) -> Option<String> {
    let mut cmd = match ssh_program {
        Some(prog) => Command::new(prog),
        None => Command::new("ssh"),
    };
    cmd.args(["-G", "--", host_lower])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let child = crate::ssh::spawn_with_etxtbsy_retry(&mut cmd).ok()?;
    let output = child.wait_with_output().ok()?;
    if !output.status.success() {
        return None;
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    for line in stdout.lines() {
        let mut parts = line.split_whitespace();
        let Some(key) = parts.next() else {
            continue;
        };
        if !key.eq_ignore_ascii_case("hostname") {
            continue;
        }
        let raw_val = parts.next()?;
        if parts.next().is_some() {
            return None;
        }
        let val = raw_val.strip_suffix('.').unwrap_or(raw_val);
        // Reject loopback targets from ssh -G so local tunnels do not merge unrelated aliases.
        if !is_valid_host(val) || (is_loopback_host(val) && !is_loopback_host(host_lower)) {
            return None;
        }
        let resolved_lower = val.to_ascii_lowercase();
        return Some(fold_github_host(&resolved_lower).to_string());
    }
    None
}

/// Return the lowercase canonical hostname for a remote URL host.
/// Resolve SSH host aliases with `ssh -G` when `is_ssh_transport` is true.
pub fn canonicalize_repo_host(
    raw_host: &str,
    is_ssh_transport: bool,
    ssh_program: Option<&Path>,
) -> String {
    let host_lower = fold_github_host(&raw_host.to_ascii_lowercase()).to_string();
    // Skip ssh -G for github.com so port-443 proxy rules do not rewrite it.
    if !is_ssh_transport || host_lower == "github.com" {
        return host_lower;
    }
    if validate_ssh_host(&host_lower).is_err() {
        return host_lower;
    }

    let cache_key = (ssh_program.map(Path::to_path_buf), host_lower.clone());
    if let Some(cached) = ssh_host_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&cache_key)
        .cloned()
    {
        return cached;
    }

    let canonical =
        resolve_ssh_hostname(&host_lower, ssh_program).unwrap_or_else(|| host_lower.clone());
    ssh_host_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(cache_key, canonical.clone());
    canonical
}

/// Normalize a remote Git URL into `<lowercase-host>/<path>`.
/// Return `None` for local filesystem paths and `file://` remotes.
pub fn normalize_repo_url(remote_url: &str) -> Option<RepoKey> {
    normalize_repo_url_with_ssh(remote_url, None)
}

/// Normalize a remote Git URL and use `ssh_program` to resolve SSH host aliases.
pub fn normalize_repo_url_with_ssh(
    remote_url: &str,
    ssh_program: Option<&Path>,
) -> Option<RepoKey> {
    let trimmed = remote_url.trim();
    if trimmed.is_empty()
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
        || has_explicit_local_prefix(trimmed)
    {
        return None;
    }

    let (raw_host, raw_path, is_ssh_transport) =
        if let Some((scheme, rest)) = trimmed.split_once("://") {
            let scheme_lower = scheme.to_ascii_lowercase();
            let is_ssh = match scheme_lower.as_str() {
                "ssh" | "git+ssh" => true,
                "https" | "http" | "git" => false,
                _ => return None,
            };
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
            (host, after_host, is_ssh)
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
            (host, after_colon, true)
        } else {
            return None;
        };

    if !is_valid_host(raw_host) {
        return None;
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

    let host_lower = canonicalize_repo_host(raw_host, is_ssh_transport, ssh_program);

    Some(RepoKey(format!("{}/{}", host_lower, segments.join("/"))))
}

/// Resolve the repository key from the `origin` remote URL or the directory name of `repo_root`.
pub fn resolve_origin_repo_key(git: &GitRunner, repo_root: &Path) -> RepoKey {
    resolve_origin_repo_key_with_ssh(git, repo_root, None)
}

/// Resolve the repository key from `origin` with `ssh_program` or use the directory name of `repo_root`.
pub fn resolve_origin_repo_key_with_ssh(
    git: &GitRunner,
    repo_root: &Path,
    ssh_program: Option<&Path>,
) -> RepoKey {
    git.git(&["remote", "get-url", "origin"])
        .ok()
        .and_then(|url| normalize_repo_url_with_ssh(&url, ssh_program))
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
    parse_github_owner_repo_with_ssh(remote_url, None)
}

/// Parse a GitHub remote URL into `(owner, repo)` and use `ssh_program` for SSH aliases.
pub fn parse_github_owner_repo_with_ssh(
    remote_url: &str,
    ssh_program: Option<&Path>,
) -> Option<(String, String)> {
    let key = normalize_repo_url_with_ssh(remote_url, ssh_program)?;
    let rest = key.as_str().strip_prefix("github.com/")?;
    let (owner, repo) = rest.split_once('/')?;
    if repo.contains('/') || !is_valid_github_segment(owner) || !is_valid_github_segment(repo) {
        return None;
    }
    Some((owner.to_string(), repo.to_string()))
}

/// Resolve the GitHub `(owner, repo)` tuple from the `origin` remote URL.
pub fn resolve_origin_github_repo(git: &GitRunner) -> Option<(String, String)> {
    resolve_origin_github_repo_with_ssh(git, None)
}

/// Resolve the GitHub `(owner, repo)` tuple from `origin` with `ssh_program`.
pub fn resolve_origin_github_repo_with_ssh(
    git: &GitRunner,
    ssh_program: Option<&Path>,
) -> Option<(String, String)> {
    let url = git.git(&["remote", "get-url", "origin"]).ok()?;
    parse_github_owner_repo_with_ssh(&url, ssh_program)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;

    #[cfg(unix)]
    fn write_fake_ssh_script(dir: &Path) -> (PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt;

        let log_file = dir.join("ssh-invocations.log");
        let fake_ssh = dir.join("fake-ssh");
        fs::write(
            &fake_ssh,
            format!(
                concat!(
                    "#!/bin/sh\n",
                    "printf '%s\\n' \"$*\" >> '{}'\n",
                    "if [ \"$1\" != \"-G\" ] || [ \"$2\" != \"--\" ]; then\n",
                    "  exit 2\n",
                    "fi\n",
                    "host=\"$3\"\n",
                    "case \"$host\" in\n",
                    "  github-entreprise|ddoghq.github.com|corp-gh)\n",
                    "    printf 'user git\\nhostname GitHub.COM\\nport 22\\n'\n",
                    "    exit 0\n",
                    "    ;;\n",
                    "  gh-ssh-proxy)\n",
                    "    printf 'hostname ssh.github.com.\\nport 443\\n'\n",
                    "    exit 0\n",
                    "    ;;\n",
                    "  gh-www-alias)\n",
                    "    printf 'hostname WWW.GITHUB.COM\\n'\n",
                    "    exit 0\n",
                    "    ;;\n",
                    "  gitlab-work)\n",
                    "    printf 'hostname GitLab.com.\\n'\n",
                    "    exit 0\n",
                    "    ;;\n",
                    "  tunnel-localhost)\n",
                    "    printf 'hostname localhost\\n'\n",
                    "    exit 0\n",
                    "    ;;\n",
                    "  tunnel-ipv4)\n",
                    "    printf 'hostname 127.0.0.1\\n'\n",
                    "    exit 0\n",
                    "    ;;\n",
                    "  tunnel-ipv6)\n",
                    "    printf 'hostname ::1\\n'\n",
                    "    exit 0\n",
                    "    ;;\n",
                    "  tunnel-ipv6-bracketed)\n",
                    "    printf 'hostname [::1]\\n'\n",
                    "    exit 0\n",
                    "    ;;\n",
                    "  invalid-target)\n",
                    "    printf 'hostname bad/host\\n'\n",
                    "    exit 0\n",
                    "    ;;\n",
                    "  broken-ssh)\n",
                    "    exit 255\n",
                    "    ;;\n",
                    "  github.com|www.github.com|ssh.github.com)\n",
                    "    printf 'hostname should-never-be-called.example\\n'\n",
                    "    exit 1\n",
                    "    ;;\n",
                    "  *)\n",
                    "    printf 'hostname %s\\n' \"$host\"\n",
                    "    exit 0\n",
                    "    ;;\n",
                    "esac\n"
                ),
                log_file.display()
            ),
        )
        .unwrap();
        let mut perms = fs::metadata(&fake_ssh).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&fake_ssh, perms).unwrap();
        (fake_ssh, log_file)
    }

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
                "https://ssh.github.com/owner/repo.git",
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
                "git@ssh.github.com:owner/repo.git",
                Some("github.com/owner/repo"),
            ),
            (
                "git@SSH.GITHUB.COM:owner/repo.git/",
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

        #[cfg(unix)]
        {
            let tmp = tempfile::tempdir().unwrap();
            let (fake_ssh, log_file) = write_fake_ssh_script(tmp.path());

            let no_ssh_spawn_cases: &[(&str, &str)] = &[
                ("git@github.com:owner/repo.git", "github.com/owner/repo"),
                ("git@GitHub.com:Owner/Repo.git", "github.com/Owner/Repo"),
                ("git@www.github.com:owner/repo.git", "github.com/owner/repo"),
                ("git@ssh.github.com:owner/repo.git", "github.com/owner/repo"),
                (
                    "ssh://git@github.com:22/owner/repo.git",
                    "github.com/owner/repo",
                ),
                (
                    "git+ssh://git@ssh.github.com/owner/repo.git",
                    "github.com/owner/repo",
                ),
                (
                    "https://ddoghq.github.com/ddoghq/web-ui.git",
                    "ddoghq.github.com/ddoghq/web-ui",
                ),
                (
                    "http://github-entreprise/ddoghq/dd-source.git",
                    "github-entreprise/ddoghq/dd-source",
                ),
                ("git://corp-gh/owner/repo.git", "corp-gh/owner/repo"),
                (
                    "git@-bad-flag-host:owner/repo.git",
                    "-bad-flag-host/owner/repo",
                ),
            ];

            for &(input, expected) in no_ssh_spawn_cases {
                let actual = normalize_repo_url_with_ssh(input, Some(&fake_ssh));
                assert_eq!(
                    actual.as_ref().map(RepoKey::as_str),
                    Some(expected),
                    "unexpected result for no-spawn input {input:?}"
                );
            }
            assert!(
                fs::read_to_string(&log_file).unwrap_or_default().is_empty(),
                "expected zero ssh invocations for non-SSH schemes, direct github.com hosts, and unsafe host tokens"
            );

            let ssh_alias_cases: &[(&str, Option<&str>)] = &[
                (
                    "git@github-entreprise:ddoghq/dd-source.git",
                    Some("github.com/ddoghq/dd-source"),
                ),
                (
                    "git@ddoghq.github.com:ddoghq/web-ui.git",
                    Some("github.com/ddoghq/web-ui"),
                ),
                (
                    "ssh://git@corp-gh:22/owner/repo.git",
                    Some("github.com/owner/repo"),
                ),
                (
                    "git+ssh://git@corp-gh/owner/repo.git",
                    Some("github.com/owner/repo"),
                ),
                (
                    "git@gh-ssh-proxy:owner/repo.git",
                    Some("github.com/owner/repo"),
                ),
                (
                    "git@gh-www-alias:owner/repo.git",
                    Some("github.com/owner/repo"),
                ),
                (
                    "git@gitlab-work:group/sub/name.git",
                    Some("gitlab.com/group/sub/name"),
                ),
                (
                    "git@unaliased.example.com:team/svc.git",
                    Some("unaliased.example.com/team/svc"),
                ),
                (
                    "git@tunnel-localhost:owner/repo.git",
                    Some("tunnel-localhost/owner/repo"),
                ),
                (
                    "git@tunnel-ipv4:owner/repo.git",
                    Some("tunnel-ipv4/owner/repo"),
                ),
                (
                    "git@tunnel-ipv6:owner/repo.git",
                    Some("tunnel-ipv6/owner/repo"),
                ),
                (
                    "git@tunnel-ipv6-bracketed:owner/repo.git",
                    Some("tunnel-ipv6-bracketed/owner/repo"),
                ),
                (
                    "git@invalid-target:owner/repo.git",
                    Some("invalid-target/owner/repo"),
                ),
                (
                    "git@broken-ssh:owner/repo.git",
                    Some("broken-ssh/owner/repo"),
                ),
                ("git@localhost:owner/repo.git", Some("localhost/owner/repo")),
            ];

            for &(input, expected) in ssh_alias_cases {
                let actual = normalize_repo_url_with_ssh(input, Some(&fake_ssh));
                assert_eq!(
                    actual.as_ref().map(RepoKey::as_str),
                    expected,
                    "unexpected result for SSH alias input {input:?}"
                );
            }

            let missing_ssh = tmp.path().join("nonexistent-ssh");
            assert_eq!(
                normalize_repo_url_with_ssh(
                    "git@github-entreprise:ddoghq/dd-source.git",
                    Some(&missing_ssh)
                ),
                Some(RepoKey::new("github-entreprise/ddoghq/dd-source"))
            );

            // Repeat lookups for cached aliases (including different case and repo paths).
            assert_eq!(
                normalize_repo_url_with_ssh(
                    "git@github-entreprise:ddoghq/web-ui.git",
                    Some(&fake_ssh)
                ),
                Some(RepoKey::new("github.com/ddoghq/web-ui"))
            );
            assert_eq!(
                normalize_repo_url_with_ssh(
                    "ssh://git@GitHub-Entreprise/ddoghq/other.git",
                    Some(&fake_ssh)
                ),
                Some(RepoKey::new("github.com/ddoghq/other"))
            );
            assert_eq!(
                normalize_repo_url_with_ssh("git@broken-ssh:owner/other.git", Some(&fake_ssh)),
                Some(RepoKey::new("broken-ssh/owner/other"))
            );

            let logged = fs::read_to_string(&log_file).unwrap();
            let lines: Vec<&str> = logged.lines().collect();
            for cached_host in ["github-entreprise", "corp-gh", "broken-ssh"] {
                let expected_line = format!("-G -- {cached_host}");
                let count = lines.iter().filter(|&&l| l == expected_line).count();
                assert_eq!(
                    count, 1,
                    "expected `{expected_line}` to be invoked once, got {count} in:\n{logged}"
                );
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
                "git@ssh.github.com:TheMouette/Vignoble.git",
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

        #[cfg(unix)]
        {
            let tmp = tempfile::tempdir().unwrap();
            let (fake_ssh, _) = write_fake_ssh_script(tmp.path());
            let alias_cases: &[(&str, Option<(&str, &str)>)] = &[
                (
                    "git@github-entreprise:ddoghq/dd-source.git",
                    Some(("ddoghq", "dd-source")),
                ),
                (
                    "git@ddoghq.github.com:ddoghq/web-ui.git",
                    Some(("ddoghq", "web-ui")),
                ),
                (
                    "ssh://git@corp-gh:22/Owner/Repo.git",
                    Some(("Owner", "Repo")),
                ),
                (
                    "git+ssh://git@gh-ssh-proxy/Owner/Repo.git",
                    Some(("Owner", "Repo")),
                ),
                ("https://ddoghq.github.com/ddoghq/web-ui.git", None),
                ("git@gitlab-work:group/repo.git", None),
                ("git@tunnel-localhost:owner/repo.git", None),
            ];
            for &(input, expected) in alias_cases {
                let expected_owned = expected.map(|(o, r)| (o.to_string(), r.to_string()));
                assert_eq!(
                    parse_github_owner_repo_with_ssh(input, Some(&fake_ssh)),
                    expected_owned,
                    "unexpected github owner/repo with SSH alias for {input:?}"
                );
            }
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

        #[cfg(unix)]
        {
            let (fake_ssh, _) = write_fake_ssh_script(tmp.path());
            run_git(&[
                "remote",
                "set-url",
                "origin",
                "git@github-entreprise:ddoghq/dd-source.git",
            ]);
            let alias_key = resolve_origin_repo_key_with_ssh(&git, &repo_dir, Some(&fake_ssh));
            assert_eq!(alias_key, RepoKey::new("github.com/ddoghq/dd-source"));
            assert!(!alias_key.is_dirname_fallback());
            assert_eq!(
                resolve_origin_github_repo_with_ssh(&git, Some(&fake_ssh)),
                Some(("ddoghq".to_string(), "dd-source".to_string()))
            );
        }

        let root_fallback = RepoKey::dirname_fallback(Path::new("/"));
        assert_eq!(root_fallback, RepoKey::new("repo"));
        assert!(root_fallback.is_dirname_fallback());
    }
}
