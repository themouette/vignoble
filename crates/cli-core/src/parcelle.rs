use crate::error::{CliError, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ParcelleConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    pub path: String,
}

impl ParcelleConfig {
    pub fn local(path: impl Into<String>) -> Self {
        Self {
            host: None,
            path: path.into(),
        }
    }

    pub fn remote(host: impl Into<String>, path: impl Into<String>) -> Self {
        Self {
            host: Some(host.into()),
            path: path.into(),
        }
    }

    pub fn is_remote(&self) -> bool {
        self.host.as_deref().is_some_and(|h| !h.trim().is_empty())
    }

    pub fn is_local(&self) -> bool {
        !self.is_remote()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct PartialParcelleConfig {
    pub host: Option<String>,
    pub path: Option<String>,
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
}
