use crate::error::{CliError, Result};
use serde::de::DeserializeOwned;
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static ATOMIC_WRITE_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathExpandContext {
    pub home_dir: PathBuf,
    pub env_overrides: BTreeMap<String, String>,
}

impl PathExpandContext {
    pub fn from_env() -> Result<Self> {
        let home_dir = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(dirs::home_dir)
            .ok_or_else(|| {
                CliError::Io(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "Could not resolve home directory",
                ))
            })?;
        let env_overrides = std::env::vars().collect();
        Ok(Self {
            home_dir,
            env_overrides,
        })
    }

    pub fn for_home(home: impl Into<PathBuf>) -> Self {
        Self {
            home_dir: home.into(),
            env_overrides: BTreeMap::new(),
        }
    }

    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env_overrides.insert(key.into(), value.into());
        self
    }

    pub fn expand_str(&self, input: &str) -> String {
        let mut out = String::with_capacity(input.len());
        let mut rest = input;

        while let Some(start) = rest.find("${") {
            out.push_str(&rest[..start]);
            let after_open = &rest[start + 2..];
            let Some(end) = after_open.find('}') else {
                out.push_str(&rest[start..]);
                rest = "";
                break;
            };
            let expr = &after_open[..end];
            let resolved = match expr.split_once(":-") {
                Some((var_name, default_val)) => self
                    .env_overrides
                    .get(var_name.trim())
                    .map(String::as_str)
                    .filter(|v| !v.is_empty())
                    .unwrap_or(default_val),
                None => self
                    .env_overrides
                    .get(expr.trim())
                    .map(String::as_str)
                    .unwrap_or(""),
            };
            out.push_str(&self.expand_leading_tilde(resolved));
            rest = &after_open[end + 1..];
        }
        out.push_str(rest);
        self.expand_leading_tilde(&out)
    }

    pub fn expand_path(&self, input: &str) -> PathBuf {
        PathBuf::from(self.expand_str(input))
    }

    fn expand_leading_tilde(&self, input: &str) -> String {
        if input == "~" {
            return self.home_dir.to_string_lossy().into_owned();
        }
        if let Some(stripped) = input
            .strip_prefix("~/")
            .or_else(|| input.strip_prefix("~\\"))
        {
            return self.home_dir.join(stripped).to_string_lossy().into_owned();
        }
        input.to_string()
    }
}

pub fn atomic_write_file(path: &Path, content: &[u8]) -> Result<()> {
    let target_path = if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        fs::canonicalize(path).unwrap_or_else(|_| {
            fs::read_link(path)
                .map(|link| {
                    if link.is_relative() {
                        path.parent().unwrap_or_else(|| Path::new(".")).join(link)
                    } else {
                        link
                    }
                })
                .unwrap_or_else(|_| path.to_path_buf())
        })
    } else {
        path.to_path_buf()
    };
    let parent = target_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    let file_name = target_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("tmp");
    let seq = ATOMIC_WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{}.tmp.{}.{}", file_name, std::process::id(), seq));

    let write_res = (|| -> std::io::Result<()> {
        let mut file = fs::File::create(&tmp_path)?;
        file.write_all(content)?;
        file.flush()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(CliError::Io(err));
    }

    if let Err(err) = fs::rename(&tmp_path, &target_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(CliError::Io(err));
    }

    Ok(())
}

/// Resolve the repository directory name from `main_repo_root` (preferred, so linked worktrees
/// still resolve to the main repository name) or `cwd`.
pub fn resolve_repo_name(cwd: &Path, main_repo_root: Option<&Path>) -> Option<String> {
    main_repo_root
        .or(Some(cwd))
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn push_global_config_candidates(
    app_name: &str,
    expand_ctx: &PathExpandContext,
    candidates: &mut Vec<PathBuf>,
) {
    let dot_name = format!(".{}", app_name);
    let dot_toml_name = format!(".{}.toml", app_name);
    let app_toml_name = format!("{}.toml", app_name);

    let home = &expand_ctx.home_dir;
    let xdg_config = expand_ctx
        .env_overrides
        .get("XDG_CONFIG_HOME")
        .map(String::as_str)
        .filter(|v| !v.is_empty())
        .map(|v| expand_ctx.expand_path(v));
    let os_config = dirs::home_dir()
        .filter(|h| h == home)
        .and_then(|_| dirs::config_dir());

    candidates.push(home.join(".config").join(app_name).join("config.toml"));
    if let Some(ref xdg) = xdg_config {
        candidates.push(xdg.join(app_name).join("config.toml"));
    }
    if let Some(ref os_cfg) = os_config {
        candidates.push(os_cfg.join(app_name).join("config.toml"));
    }

    candidates.push(home.join(".config").join(&app_toml_name));
    if let Some(ref xdg) = xdg_config {
        candidates.push(xdg.join(&app_toml_name));
    }
    if let Some(ref os_cfg) = os_config {
        candidates.push(os_cfg.join(&app_toml_name));
    }

    candidates.push(home.join(".config").join(app_name));
    candidates.push(home.join(&dot_name));
    candidates.push(home.join(&dot_toml_name));
}

fn push_parcelles_config_candidates(
    app_name: &str,
    expand_ctx: &PathExpandContext,
    candidates: &mut Vec<PathBuf>,
) {
    let home = &expand_ctx.home_dir;
    let xdg_config = expand_ctx
        .env_overrides
        .get("XDG_CONFIG_HOME")
        .map(String::as_str)
        .filter(|v| !v.is_empty())
        .map(|v| expand_ctx.expand_path(v));
    let os_config = dirs::home_dir()
        .filter(|h| h == home)
        .and_then(|_| dirs::config_dir());

    candidates.push(
        home.join(".config")
            .join(app_name)
            .join(crate::parcelle::PARCELLES_FILE_NAME),
    );
    if let Some(ref xdg) = xdg_config {
        candidates.push(
            xdg.join(app_name)
                .join(crate::parcelle::PARCELLES_FILE_NAME),
        );
    }
    if let Some(ref os_cfg) = os_config {
        candidates.push(
            os_cfg
                .join(app_name)
                .join(crate::parcelle::PARCELLES_FILE_NAME),
        );
    }
}

fn push_repo_config_candidates(
    app_name: &str,
    repo_key: &str,
    expand_ctx: Option<&PathExpandContext>,
    candidates: &mut Vec<PathBuf>,
) {
    let repo_toml = format!("{}.toml", repo_key);
    if let Some(ctx) = expand_ctx {
        let repos_dir = ctx.home_dir.join(".config").join(app_name).join("repos");
        candidates.push(repos_dir.join(&repo_toml));
        candidates.push(repos_dir.join(repo_key));
        if let Some(xdg) = ctx
            .env_overrides
            .get("XDG_CONFIG_HOME")
            .map(String::as_str)
            .filter(|v| !v.is_empty())
            .map(|v| ctx.expand_path(v))
        {
            let xdg_repos = xdg.join(app_name).join("repos");
            candidates.push(xdg_repos.join(&repo_toml));
            candidates.push(xdg_repos.join(repo_key));
        }
        if dirs::home_dir().as_ref() == Some(&ctx.home_dir) {
            if let Some(os_config) = dirs::config_dir() {
                let repos_dir = os_config.join(app_name).join("repos");
                candidates.push(repos_dir.join(&repo_toml));
                candidates.push(repos_dir.join(repo_key));
            }
        }
    } else if let Some(os_config) = dirs::config_dir() {
        let repos_dir = os_config.join(app_name).join("repos");
        candidates.push(repos_dir.join(&repo_toml));
        candidates.push(repos_dir.join(repo_key));
    }
}

/// Return ordered global/user config file paths (under `expand_ctx.home_dir` / `XDG_CONFIG_HOME`)
/// from lowest precedence to highest precedence, excluding any repo-local or ancestor directories.
pub fn discover_global_config_paths(
    app_name: &str,
    expand_ctx: &PathExpandContext,
) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    push_global_config_candidates(app_name, expand_ctx, &mut candidates);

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

/// Return ordered config file paths from lowest precedence to highest precedence.
///
/// Order:
/// 1. `~/.config/<app_name>/config.toml`, `$XDG_CONFIG_HOME/<app_name>/config.toml`, and `dirs::config_dir()/<app_name>/config.toml`
/// 2. `~/.config/<app_name>.toml`, `$XDG_CONFIG_HOME/<app_name>.toml`, and `dirs::config_dir()/<app_name>.toml`
/// 3. `~/.config/<app_name>` (when it is a regular file)
/// 4. `~/.<app_name>` and `~/.<app_name>.toml`
/// 5. `~/.config/<app_name>/parcelles.toml`, `$XDG_CONFIG_HOME/<app_name>/parcelles.toml`, and `dirs::config_dir()/<app_name>/parcelles.toml`
/// 6. `~/.config/<app_name>/repos/<repo>.toml`, `$XDG_CONFIG_HOME/<app_name>/repos/<repo>.toml`, `dirs::config_dir()/<app_name>/repos/<repo>.toml`, and `~/.config/<app_name>/repos/<repo>` (followed by `<parcelle_name>` when provided)
/// 7. `<parent>/.<app_name>` and `<parent>/.<app_name>.toml` walking down from `/` to parent of `cwd`
/// 8. `<main_repo_root>/.<app_name>` and `<main_repo_root>/.<app_name>.toml`
/// 9. `<cwd>/.<app_name>` and `<cwd>/.<app_name>.toml`
pub fn discover_cascading_paths(
    app_name: &str,
    cwd: &Path,
    main_repo_root: Option<&Path>,
) -> Vec<PathBuf> {
    discover_cascading_paths_with_parcelle(app_name, cwd, main_repo_root, None)
}

/// Return ordered config file paths from lowest to highest precedence, including optional parcelle-specific repo overrides.
pub fn discover_cascading_paths_with_parcelle(
    app_name: &str,
    cwd: &Path,
    main_repo_root: Option<&Path>,
    parcelle_name: Option<&str>,
) -> Vec<PathBuf> {
    let expand_ctx = PathExpandContext::from_env().ok();
    discover_cascading_paths_with_context(
        app_name,
        cwd,
        main_repo_root,
        parcelle_name,
        expand_ctx.as_ref(),
    )
}

pub fn discover_cascading_paths_with_context(
    app_name: &str,
    cwd: &Path,
    main_repo_root: Option<&Path>,
    parcelle_name: Option<&str>,
    expand_ctx: Option<&PathExpandContext>,
) -> Vec<PathBuf> {
    let dot_name = format!(".{}", app_name);
    let dot_toml_name = format!(".{}.toml", app_name);
    let mut candidates = Vec::new();

    if let Some(ctx) = expand_ctx {
        push_global_config_candidates(app_name, ctx, &mut candidates);
        push_parcelles_config_candidates(app_name, ctx, &mut candidates);
    }

    if let Some(repo_name) = resolve_repo_name(cwd, main_repo_root) {
        push_repo_config_candidates(app_name, &repo_name, expand_ctx, &mut candidates);
    }
    if let Some(p_name) = parcelle_name.map(str::trim).filter(|s| !s.is_empty()) {
        push_repo_config_candidates(app_name, p_name, expand_ctx, &mut candidates);
    }

    let mut ancestors: Vec<&Path> = cwd.ancestors().collect();
    ancestors.reverse();
    for dir in ancestors {
        if dir != cwd {
            candidates.push(dir.join(&dot_name));
            candidates.push(dir.join(&dot_toml_name));
        }
    }

    if let Some(repo_root) = main_repo_root {
        let mut repo_ancestors: Vec<&Path> = repo_root.ancestors().collect();
        repo_ancestors.reverse();
        for dir in repo_ancestors {
            if dir != repo_root {
                candidates.push(dir.join(&dot_name));
                candidates.push(dir.join(&dot_toml_name));
            }
        }
        candidates.push(repo_root.join(&dot_name));
        candidates.push(repo_root.join(&dot_toml_name));
    }

    candidates.push(cwd.join(&dot_name));
    candidates.push(cwd.join(&dot_toml_name));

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

pub fn load_toml_file<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let contents = fs::read_to_string(path).map_err(|e| CliError::ConfigLoad {
        path: path.display().to_string(),
        error: e.to_string(),
    })?;

    toml::from_str(&contents).map_err(|e| CliError::ConfigLoad {
        path: path.display().to_string(),
        error: e.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_discover_cascading_paths_orders_parent_before_child_and_toml_after_extensionless() {
        let tmp = tempdir().unwrap();
        let parent = tmp.path().join("workspace");
        let child = parent.join("repo").join("subdir");
        fs::create_dir_all(&child).unwrap();

        let parent_cfg = parent.join(".vignoble");
        let repo_cfg = parent.join("repo").join(".vignoble");
        let repo_toml_cfg = parent.join("repo").join(".vignoble.toml");
        let child_cfg = child.join(".vignoble.toml");

        fs::write(&parent_cfg, "remote = 'upstream'\n").unwrap();
        fs::write(&repo_cfg, "remote = 'origin'\n").unwrap();
        fs::write(&repo_toml_cfg, "squash = false\n").unwrap();
        fs::write(&child_cfg, "squash = true\n").unwrap();

        let found = discover_cascading_paths("vignoble", &child, None);
        let p_idx = found.iter().position(|p| p == &parent_cfg).unwrap();
        let r_idx = found.iter().position(|p| p == &repo_cfg).unwrap();
        let rt_idx = found.iter().position(|p| p == &repo_toml_cfg).unwrap();
        let c_idx = found.iter().position(|p| p == &child_cfg).unwrap();

        assert!(p_idx < r_idx);
        assert!(r_idx < rt_idx);
        assert!(rt_idx < c_idx);
    }

    #[test]
    fn test_discover_includes_main_repo_root_for_linked_worktree() {
        let tmp = tempdir().unwrap();
        let main_repo = tmp.path().join("main-repo");
        let linked_wt = tmp.path().join("worktrees").join("wt-1");
        fs::create_dir_all(&main_repo).unwrap();
        fs::create_dir_all(&linked_wt).unwrap();

        let main_cfg = main_repo.join(".vignoble.toml");
        let wt_cfg = linked_wt.join(".vignoble");
        fs::write(&main_cfg, "remote = 'origin'\n").unwrap();
        fs::write(&wt_cfg, "squash = true\n").unwrap();

        let found = discover_cascading_paths("vignoble", &linked_wt, Some(&main_repo));
        let main_idx = found.iter().position(|p| p == &main_cfg).unwrap();
        let wt_idx = found.iter().position(|p| p == &wt_cfg).unwrap();
        assert!(main_idx < wt_idx);
    }

    #[test]
    fn test_discover_cascading_paths_includes_parcelles_toml_and_parcelle_repo_dropin() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let repo = tmp.path().join("work").join("web-ui");
        fs::create_dir_all(&repo).unwrap();

        let cfg_dir = home.join(".config").join("vignoble");
        let global_cfg = cfg_dir.join("config.toml");
        let parcelles_cfg = cfg_dir.join("parcelles.toml");
        let basename_dropin = cfg_dir.join("repos").join("web-ui.toml");
        let parcelle_dropin = cfg_dir.join("repos").join("work").join("web-ui.toml");
        let local_cfg = repo.join(".vignoble.toml");

        fs::create_dir_all(parcelle_dropin.parent().unwrap()).unwrap();
        fs::write(&global_cfg, "[saisonnier]\ndefault_profile = 'pi'\n").unwrap();
        fs::write(&parcelles_cfg, "[parcelle.\"work/web-ui\"]\n").unwrap();
        fs::write(&basename_dropin, "[saisonnier]\nbase = 'origin/main'\n").unwrap();
        fs::write(&parcelle_dropin, "[saisonnier]\nbase = 'origin/prod'\n").unwrap();
        fs::write(&local_cfg, "[saisonnier]\ndefault_model = 'opus'\n").unwrap();

        let ctx = PathExpandContext::for_home(&home);
        let found = discover_cascading_paths_with_context(
            "vignoble",
            &repo,
            Some(&repo),
            Some("work/web-ui"),
            Some(&ctx),
        );

        let g_idx = found.iter().position(|p| p == &global_cfg).unwrap();
        let p_idx = found.iter().position(|p| p == &parcelles_cfg).unwrap();
        let b_idx = found.iter().position(|p| p == &basename_dropin).unwrap();
        let pd_idx = found.iter().position(|p| p == &parcelle_dropin).unwrap();
        let l_idx = found.iter().position(|p| p == &local_cfg).unwrap();

        assert!(g_idx < p_idx);
        assert!(p_idx < b_idx);
        assert!(b_idx < pd_idx);
        assert!(pd_idx < l_idx);
    }

    #[test]
    fn test_resolve_repo_name_prefers_main_repo_root() {
        let cwd = Path::new("/Users/dev/worktrees/syrah");
        let main_repo = Path::new("/Users/dev/projects/web-ui");
        assert_eq!(
            resolve_repo_name(cwd, Some(main_repo)).as_deref(),
            Some("web-ui")
        );
        assert_eq!(resolve_repo_name(cwd, None).as_deref(), Some("syrah"));
    }

    #[test]
    fn test_path_expand_context_expands_tilde_and_env_fallbacks() {
        let tmp = tempdir().unwrap();
        let ctx = PathExpandContext::for_home(tmp.path());

        assert_eq!(ctx.expand_path("~"), tmp.path());
        assert_eq!(
            ctx.expand_path("~/.config/vignoble/config.toml"),
            tmp.path().join(".config/vignoble/config.toml")
        );
        assert_eq!(
            ctx.expand_path("${CLAUDE_CONFIG_DIR:-~/.claude}/projects/*/{session_id}.jsonl"),
            tmp.path().join(".claude/projects/*/{session_id}.jsonl")
        );

        // Empty env override falls back to the `:-` default.
        let empty_override = ctx.clone().with_env("CLAUDE_CONFIG_DIR", "");
        assert_eq!(
            empty_override.expand_path("${CLAUDE_CONFIG_DIR:-~/.claude}/projects"),
            tmp.path().join(".claude/projects")
        );

        // Non-empty env override takes precedence and supports `~` inside the override value.
        let custom_override = ctx
            .with_env("CLAUDE_CONFIG_DIR", "~/custom-claude")
            .with_env("PI_CODING_AGENT_DIR", "/opt/pi/agent");
        assert_eq!(
            custom_override.expand_path("${CLAUDE_CONFIG_DIR:-~/.claude}/projects"),
            tmp.path().join("custom-claude/projects")
        );
        assert_eq!(
            custom_override
                .expand_path("${PI_CODING_AGENT_DIR:-~/.pi/agent}/skills/vignoble/SKILL.md"),
            PathBuf::from("/opt/pi/agent/skills/vignoble/SKILL.md")
        );
    }

    #[test]
    fn test_atomic_write_file_creates_parents_and_replaces_target() {
        let tmp = tempdir().unwrap();
        let target = tmp.path().join("nested").join("dir").join("config.toml");

        atomic_write_file(&target, b"first = 1\n").unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "first = 1\n");

        atomic_write_file(&target, b"second = 2\n").unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "second = 2\n");

        let entries: Vec<_> = fs::read_dir(target.parent().unwrap())
            .unwrap()
            .flatten()
            .collect();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path(), target);
    }
}
