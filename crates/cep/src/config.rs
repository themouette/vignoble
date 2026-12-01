use cli_core::{
    config::{
        discover_cascading_paths_with_context, discover_cascading_paths_with_parcelle,
        load_toml_file, resolve_repo_name, PathExpandContext,
    },
    Result as CliResult,
};
use git_core::GitRunner;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub const APP_NAME: &str = "vignoble";
pub const DEFAULT_TEMPLATE: &str = "{repo}-worktrees/{name}";

/// Discover unified `vignoble` configuration files in precedence order.
pub fn discover_config_paths(cwd: &Path, main_repo_root: Option<&Path>) -> Vec<PathBuf> {
    let expand_ctx = PathExpandContext::from_env().ok();
    let inferred = infer_local_parcelle_name(cwd, main_repo_root, expand_ctx.as_ref());
    discover_config_paths_with_parcelle(cwd, main_repo_root, inferred.as_deref())
}

/// Discover unified `vignoble` configuration files in precedence order, including parcelle-specific overrides.
pub fn discover_config_paths_with_parcelle(
    cwd: &Path,
    main_repo_root: Option<&Path>,
    parcelle_name: Option<&str>,
) -> Vec<PathBuf> {
    discover_cascading_paths_with_parcelle(APP_NAME, cwd, main_repo_root, parcelle_name)
}

fn infer_local_parcelle_name(
    cwd: &Path,
    main_repo_root: Option<&Path>,
    expand_ctx: Option<&PathExpandContext>,
) -> Option<String> {
    let target_root = main_repo_root.unwrap_or(cwd);
    let target_canon = target_root.canonicalize().ok();
    expand_ctx
        .and_then(|ctx| cli_core::parcelle::load_registered_parcelles(ctx).ok())
        .and_then(|parcelles| {
            parcelles.into_iter().find_map(|(name, cfg)| {
                if !cfg.is_local() {
                    return None;
                }
                let cfg_path = Path::new(&cfg.path);
                let matches = cfg_path == target_root
                    || (target_canon.is_some() && cfg_path.canonicalize().ok() == target_canon);
                matches.then_some(name)
            })
        })
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct PartialCepSection {
    pub location: Option<String>,
    pub template: Option<String>,
    pub base_ref: Option<String>,
}

/// Per-repository block under `[repos."<repo>"]` in a config file.
/// Supports both `[repos."<repo>".cep]` and shorthand keys directly under `[repos."<repo>"]`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct RepoPartialConfig {
    pub location: Option<String>,
    pub template: Option<String>,
    pub base_ref: Option<String>,
    pub cep: Option<PartialCepSection>,
}

/// Partial config deserialized from a unified `vignoble` config file.
/// Supports `[cep]`-namespaced keys, top-level keys, and `[repos."<repo>"]` overrides.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct PartialConfig {
    pub location: Option<String>,
    pub template: Option<String>,
    pub base_ref: Option<String>,
    pub cep: Option<PartialCepSection>,
    pub repos: HashMap<String, RepoPartialConfig>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveConfig {
    pub location: Option<String>,
    pub template: String,
    pub base_ref: Option<String>,
}

impl Default for EffectiveConfig {
    fn default() -> Self {
        Self {
            location: None,
            template: DEFAULT_TEMPLATE.to_string(),
            base_ref: None,
        }
    }
}

impl EffectiveConfig {
    fn apply_section(mut self, section: PartialCepSection) -> Self {
        if let Some(location) = section.location {
            self.location = Some(location);
        }
        if let Some(template) = section.template {
            self.template = template;
        }
        if let Some(base_ref) = section.base_ref {
            self.base_ref = Some(base_ref);
        }
        self
    }

    fn apply_repo_partial(self, repo_cfg: RepoPartialConfig) -> Self {
        let repo_top = PartialCepSection {
            location: repo_cfg.location,
            template: repo_cfg.template,
            base_ref: repo_cfg.base_ref,
        };
        let mut updated = self.apply_section(repo_top);
        if let Some(repo_cep) = repo_cfg.cep {
            updated = updated.apply_section(repo_cep);
        }
        updated
    }

    pub fn apply_partial(self, partial: PartialConfig) -> Self {
        self.apply_partial_for_repo_and_parcelle(partial, None, None)
    }

    pub fn apply_partial_for_repo(self, partial: PartialConfig, repo_name: Option<&str>) -> Self {
        self.apply_partial_for_repo_and_parcelle(partial, repo_name, None)
    }

    pub fn apply_partial_for_repo_and_parcelle(
        self,
        mut partial: PartialConfig,
        repo_name: Option<&str>,
        parcelle_name: Option<&str>,
    ) -> Self {
        let top_level = PartialCepSection {
            location: partial.location,
            template: partial.template,
            base_ref: partial.base_ref,
        };
        let mut updated = self.apply_section(top_level);
        if let Some(cep_section) = partial.cep {
            updated = updated.apply_section(cep_section);
        }
        if let Some(name) = repo_name {
            if let Some(repo_cfg) = partial.repos.remove(name) {
                updated = updated.apply_repo_partial(repo_cfg);
            }
        }
        if let Some(p_name) = parcelle_name.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some((_, basename)) = p_name.rsplit_once('/') {
                if repo_name != Some(basename) {
                    if let Some(repo_cfg) = partial.repos.remove(basename) {
                        updated = updated.apply_repo_partial(repo_cfg);
                    }
                }
            }
            if let Some(parcelle_cfg) = partial.repos.remove(p_name) {
                updated = updated.apply_repo_partial(parcelle_cfg);
            }
        }
        updated
    }

    pub fn load(cwd: &Path, main_repo_root: Option<&Path>) -> CliResult<Self> {
        Self::load_with_parcelle(cwd, main_repo_root, None)
    }

    pub fn load_with_parcelle(
        cwd: &Path,
        main_repo_root: Option<&Path>,
        parcelle_name: Option<&str>,
    ) -> CliResult<Self> {
        let expand_ctx = PathExpandContext::from_env().ok();
        Self::load_with_context(cwd, main_repo_root, parcelle_name, expand_ctx.as_ref())
    }

    pub fn load_with_context(
        cwd: &Path,
        main_repo_root: Option<&Path>,
        parcelle_name: Option<&str>,
        expand_ctx: Option<&PathExpandContext>,
    ) -> CliResult<Self> {
        let mut config = EffectiveConfig::default();
        let repo_name = resolve_repo_name(cwd, main_repo_root);
        let inferred_parcelle = if parcelle_name.is_none() {
            infer_local_parcelle_name(cwd, main_repo_root, expand_ctx)
        } else {
            None
        };
        let effective_parcelle = parcelle_name.or(inferred_parcelle.as_deref());
        let paths = discover_cascading_paths_with_context(
            APP_NAME,
            cwd,
            main_repo_root,
            effective_parcelle,
            expand_ctx,
        );
        for path in paths {
            let partial: PartialConfig = load_toml_file(&path)?;
            config = config.apply_partial_for_repo_and_parcelle(
                partial,
                repo_name.as_deref(),
                effective_parcelle,
            );
        }
        Ok(config)
    }

    /// Resolve the target filesystem path for a new worktree named `name`.
    pub fn resolve_worktree_path(&self, main_repo_root: &Path, name: &str) -> PathBuf {
        let repo = main_repo_root
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("repo");
        let parent_dir = main_repo_root.parent().unwrap_or(main_repo_root);
        let parent_str = parent_dir.to_string_lossy();

        let expanded_template_str =
            expand_placeholders(&self.template, repo, name, parent_str.as_ref());
        let expanded_template = expand_tilde(&expanded_template_str);

        if expanded_template.is_absolute() {
            return expanded_template;
        }

        let base_dir = match &self.location {
            Some(loc) => {
                let expanded_loc_str = expand_placeholders(loc, repo, name, parent_str.as_ref());
                let expanded_loc = expand_tilde(&expanded_loc_str);
                if expanded_loc.is_absolute() {
                    expanded_loc
                } else {
                    parent_dir.join(expanded_loc)
                }
            }
            None => parent_dir.to_path_buf(),
        };

        base_dir.join(expanded_template)
    }

    /// Resolve the base ref to use when creating a worktree or new branch:
    /// 1. Explicit CLI `--base` argument
    /// 2. Explicit `[cep] base_ref` config value
    /// 3. Inferred repository default branch (`origin/HEAD`, `origin/main`, `origin/master`, `origin/prod`, or local equivalent)
    pub fn resolve_base_ref(&self, git: &GitRunner, cli_base: Option<&str>) -> Option<String> {
        if let Some(explicit) = cli_base.filter(|s| !s.is_empty()) {
            return Some(explicit.to_string());
        }
        if let Some(configured) = self.base_ref.as_deref().filter(|s| !s.is_empty()) {
            return Some(configured.to_string());
        }
        git.infer_default_base_ref("origin")
    }
}

fn expand_placeholders(input: &str, repo: &str, name: &str, parent: &str) -> String {
    input
        .replace("{repo}", repo)
        .replace("{name}", name)
        .replace("{parent}", parent)
}

fn expand_tilde(path_str: &str) -> PathBuf {
    let home_dir = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(dirs::home_dir);

    if path_str == "~" {
        return home_dir.unwrap_or_else(|| PathBuf::from("~"));
    }
    if let Some(rest) = path_str.strip_prefix("~/") {
        if let Some(home) = home_dir {
            return home.join(rest);
        }
    }
    PathBuf::from(path_str)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_resolve_worktree_path_uses_parent_and_repo_worktrees() {
        let cfg = EffectiveConfig::default();
        let main_repo = Path::new("/Users/dev/projects/my-app");
        let resolved = cfg.resolve_worktree_path(main_repo, "syrah");
        assert_eq!(
            resolved,
            PathBuf::from("/Users/dev/projects/my-app-worktrees/syrah")
        );
    }

    #[test]
    fn test_custom_location_and_template_expansion() {
        let toml_str = r#"
[cep]
location = "/tmp/wt-pool"
template = "{repo}/{name}"
base_ref = "origin/main"

[sarment]
remote = "origin"
"#;
        let partial: PartialConfig = toml::from_str(toml_str).unwrap();
        let cfg = EffectiveConfig::default().apply_partial(partial);
        assert_eq!(cfg.base_ref.as_deref(), Some("origin/main"));

        let main_repo = Path::new("/Users/dev/projects/my-app");
        let resolved = cfg.resolve_worktree_path(main_repo, "merlot");
        assert_eq!(resolved, PathBuf::from("/tmp/wt-pool/my-app/merlot"));
    }

    #[test]
    fn test_inline_repos_section_overrides_cep_config() {
        let toml_str = r#"
[cep]
location = "~/worktrees"
template = "{repo}/{name}"

[repos."dd-source".cep]
location = "/Volumes/fast-ssd/worktrees"
base_ref = "origin/main"
"#;
        let partial: PartialConfig = toml::from_str(toml_str).unwrap();
        let cfg = EffectiveConfig::default().apply_partial_for_repo(partial, Some("dd-source"));
        assert_eq!(cfg.location.as_deref(), Some("/Volumes/fast-ssd/worktrees"));
        assert_eq!(cfg.base_ref.as_deref(), Some("origin/main"));
    }

    #[test]
    fn test_parcelle_name_takes_precedence_over_repo_basename_and_loads_dropin() {
        let toml_str = r#"
[cep]
location = "~/default-wt"

[repos."web-ui".cep]
location = "/Volumes/basename-wt"
base_ref = "origin/main"

[repos."work/web-ui".cep]
location = "/Volumes/parcelle-wt"
"#;
        let partial: PartialConfig = toml::from_str(toml_str).unwrap();
        let cfg = EffectiveConfig::default().apply_partial_for_repo_and_parcelle(
            partial,
            Some("web-ui"),
            Some("work/web-ui"),
        );
        assert_eq!(cfg.location.as_deref(), Some("/Volumes/parcelle-wt"));
        assert_eq!(cfg.base_ref.as_deref(), Some("origin/main"));

        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let repo = tmp.path().join("work").join("web-ui");
        std::fs::create_dir_all(&repo).unwrap();

        let dropin_dir = home.join(".config/vignoble/repos/work");
        std::fs::create_dir_all(&dropin_dir).unwrap();
        std::fs::write(
            dropin_dir.join("web-ui.toml"),
            "[cep]\nlocation = '/srv/work-web-ui-wt'\nbase_ref = 'origin/prod'\n",
        )
        .unwrap();

        let expand_ctx = PathExpandContext::for_home(&home);
        let loaded = EffectiveConfig::load_with_context(
            &repo,
            Some(&repo),
            Some("work/web-ui"),
            Some(&expand_ctx),
        )
        .unwrap();
        assert_eq!(loaded.location.as_deref(), Some("/srv/work-web-ui-wt"));
        assert_eq!(loaded.base_ref.as_deref(), Some("origin/prod"));
    }
}
