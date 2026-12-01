use anyhow::{anyhow, bail, Context, Result as AnyhowResult};
pub use cli_core::parcelle::{ParcelleConfig, PartialParcelleConfig};
use cli_core::{
    config::{
        atomic_write_file, discover_cascading_paths_with_context,
        discover_cascading_paths_with_parcelle, discover_global_config_paths, load_toml_file,
        resolve_repo_name, PathExpandContext,
    },
    parcelle::{apply_partial_parcelles, discover_parcelles_toml_paths},
    ui::{color_str, GREEN_TICK_SYMBOL},
    Result as CliResult,
};
use dialoguer::{console::Term, theme::ColorfulTheme, Select};
use git_core::GitRunner;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use toml_edit::{value, DocumentMut, Item, Table};

pub const APP_NAME: &str = "vignoble";
pub const DEFAULT_BRANCH_TEMPLATE: &str = "saisonnier/{run_id}";
pub const DEFAULTS_TOML: &str = include_str!("defaults.toml");
pub const BUILTIN_PROFILE_SLUGS: &[&str] = &["claude", "codex", "opencode", "pi", "vibe"];
pub const NO_DEFAULT_PROFILE_ERR: &str = "No default agent profile configured. Pass '--profile <agent>' or run 'vignoble plugin install' to choose a default agent.";

pub fn discover_config_paths(cwd: &Path, main_repo_root: Option<&Path>) -> Vec<PathBuf> {
    let expand_ctx = PathExpandContext::from_env().ok();
    let inferred = infer_local_parcelle_name(cwd, main_repo_root, expand_ctx.as_ref());
    discover_config_paths_with_parcelle(cwd, main_repo_root, inferred.as_deref())
}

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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum CommandSpec {
    Shell(String),
    Argv(Vec<String>),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PluginFileSpec {
    pub path: String,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum JsonPatchOp {
    SetKey {
        pointer: Vec<String>,
        value: Value,
    },
    UpsertArrayBySubstring {
        pointer: Vec<String>,
        match_substring: String,
        value: Value,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct JsonPatchSpec {
    pub path: String,
    #[serde(flatten)]
    pub op: JsonPatchOp,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum TomlPatchOp {
    UpsertArrayOfTablesBySubstring {
        key: String,
        match_substring: String,
        entries: Vec<BTreeMap<String, String>>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TomlPatchSpec {
    pub path: String,
    #[serde(flatten)]
    pub op: TomlPatchOp,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct PluginConfig {
    pub install_dir: String,
    pub skill_path: String,
    pub cleanup_dirs: Vec<String>,
    pub files: Vec<PluginFileSpec>,
    pub json_patches: Vec<JsonPatchSpec>,
    pub toml_patches: Vec<TomlPatchSpec>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct PartialPluginConfig {
    pub install_dir: Option<String>,
    pub skill_path: Option<String>,
    pub cleanup_dirs: Option<Vec<String>>,
    pub files: Option<Vec<PluginFileSpec>>,
    pub json_patches: Option<Vec<JsonPatchSpec>>,
    pub toml_patches: Option<Vec<TomlPatchSpec>>,
}

impl PluginConfig {
    pub fn is_configured(&self) -> bool {
        !self.install_dir.trim().is_empty() && !self.skill_path.trim().is_empty()
    }

    pub fn apply(&mut self, partial: PartialPluginConfig) {
        if let Some(install_dir) = partial.install_dir {
            let trimmed = install_dir.trim();
            if !trimmed.is_empty() {
                self.install_dir = trimmed.to_string();
            }
        }
        if let Some(skill_path) = partial.skill_path {
            let trimmed = skill_path.trim();
            if !trimmed.is_empty() {
                self.skill_path = trimmed.to_string();
            }
        }
        if let Some(cleanup_dirs) = partial.cleanup_dirs {
            self.cleanup_dirs = cleanup_dirs;
        }
        if let Some(files) = partial.files {
            self.files = files;
        }
        if let Some(json_patches) = partial.json_patches {
            self.json_patches = json_patches;
        }
        if let Some(toml_patches) = partial.toml_patches {
            self.toml_patches = toml_patches;
        }
    }
}

/// Strict schema for `defaults.toml`. Every built-in agent profile must define every field.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CompleteBuiltInConfig {
    pub saisonnier: CompleteBuiltInSaisonnierSection,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CompleteBuiltInSaisonnierSection {
    #[serde(default)]
    pub use_main_worktree: bool,
    pub profiles: BTreeMap<String, CompleteBuiltInProfile>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CompleteBuiltInProfile {
    pub display_name: String,
    pub run: CommandSpec,
    pub interactive: CommandSpec,
    pub resume: CommandSpec,
    pub session_file: String,
    pub plugin: CompleteBuiltInPluginSpec,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CompleteBuiltInPluginSpec {
    pub install_dir: String,
    pub skill_path: String,
    pub cleanup_dirs: Vec<String>,
    #[serde(default)]
    pub files: Vec<PluginFileSpec>,
    #[serde(default)]
    pub json_patches: Vec<CompleteBuiltInJsonPatchSpec>,
    #[serde(default)]
    pub toml_patches: Vec<CompleteBuiltInTomlPatchSpec>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum CompleteBuiltInJsonPatchSpec {
    SetKey {
        path: String,
        pointer: Vec<String>,
        value: Value,
    },
    UpsertArrayBySubstring {
        path: String,
        pointer: Vec<String>,
        match_substring: String,
        value: Value,
    },
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum CompleteBuiltInTomlPatchSpec {
    UpsertArrayOfTablesBySubstring {
        path: String,
        key: String,
        match_substring: String,
        entries: Vec<BTreeMap<String, String>>,
    },
}

impl CommandSpec {
    pub fn is_non_empty(&self) -> bool {
        match self {
            Self::Shell(script) => !script.trim().is_empty(),
            Self::Argv(args) => !args.is_empty() && args.iter().all(|a| !a.trim().is_empty()),
        }
    }
}

impl CompleteBuiltInConfig {
    pub fn parse_and_validate(toml_str: &str) -> Result<Self, String> {
        let parsed: Self = toml::from_str(toml_str).map_err(|e| e.to_string())?;
        if parsed.saisonnier.profiles.is_empty() {
            return Err("Built-in config must define at least one profile".to_string());
        }
        for (slug, profile) in &parsed.saisonnier.profiles {
            if profile.display_name.trim().is_empty() {
                return Err(format!(
                    "Built-in profile '{}' has empty display_name",
                    slug
                ));
            }
            if !profile.run.is_non_empty() {
                return Err(format!("Built-in profile '{}' has empty run command", slug));
            }
            if !profile.interactive.is_non_empty() {
                return Err(format!(
                    "Built-in profile '{}' has empty interactive command",
                    slug
                ));
            }
            if !profile.resume.is_non_empty() {
                return Err(format!(
                    "Built-in profile '{}' has empty resume command",
                    slug
                ));
            }
            if profile.session_file.trim().is_empty() {
                return Err(format!(
                    "Built-in profile '{}' has empty session_file",
                    slug
                ));
            }
            if profile.plugin.install_dir.trim().is_empty() {
                return Err(format!(
                    "Built-in profile '{}' has empty plugin.install_dir",
                    slug
                ));
            }
            if profile.plugin.skill_path.trim().is_empty() {
                return Err(format!(
                    "Built-in profile '{}' has empty plugin.skill_path",
                    slug
                ));
            }
            if profile.plugin.cleanup_dirs.is_empty()
                || profile
                    .plugin
                    .cleanup_dirs
                    .iter()
                    .any(|d| d.trim().is_empty())
            {
                return Err(format!(
                    "Built-in profile '{}' must define non-empty plugin.cleanup_dirs",
                    slug
                ));
            }
            if profile.plugin.files.is_empty()
                && profile.plugin.json_patches.is_empty()
                && profile.plugin.toml_patches.is_empty()
            {
                return Err(format!(
                    "Built-in profile '{}' must define plugin.files, plugin.json_patches, or plugin.toml_patches",
                    slug
                ));
            }
            for file in &profile.plugin.files {
                if file.path.trim().is_empty() || file.content.trim().is_empty() {
                    return Err(format!(
                        "Built-in profile '{}' has empty plugin.files entry",
                        slug
                    ));
                }
            }
            for patch in &profile.plugin.json_patches {
                match patch {
                    CompleteBuiltInJsonPatchSpec::SetKey { path, pointer, .. } => {
                        if path.trim().is_empty() || pointer.is_empty() {
                            return Err(format!(
                                "Built-in profile '{}' has invalid set_key json_patch",
                                slug
                            ));
                        }
                    }
                    CompleteBuiltInJsonPatchSpec::UpsertArrayBySubstring {
                        path,
                        pointer,
                        match_substring,
                        ..
                    } => {
                        if path.trim().is_empty()
                            || pointer.is_empty()
                            || match_substring.trim().is_empty()
                        {
                            return Err(format!(
                                "Built-in profile '{}' has invalid upsert_array_by_substring json_patch",
                                slug
                            ));
                        }
                    }
                }
            }
            for patch in &profile.plugin.toml_patches {
                match patch {
                    CompleteBuiltInTomlPatchSpec::UpsertArrayOfTablesBySubstring {
                        path,
                        key,
                        match_substring,
                        entries,
                    } => {
                        if path.trim().is_empty()
                            || key.trim().is_empty()
                            || match_substring.trim().is_empty()
                            || entries.is_empty()
                            || entries.iter().any(|e| {
                                e.is_empty()
                                    || e.iter()
                                        .any(|(k, v)| k.trim().is_empty() || v.trim().is_empty())
                            })
                        {
                            return Err(format!(
                                "Built-in profile '{}' has invalid upsert_array_of_tables_by_substring toml_patch",
                                slug
                            ));
                        }
                    }
                }
            }
        }
        Ok(parsed)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct PartialProfileConfig {
    pub display_name: Option<String>,
    pub run: Option<CommandSpec>,
    pub interactive: Option<CommandSpec>,
    pub resume: Option<CommandSpec>,
    pub session_file: Option<String>,
    #[serde(alias = "default_model")]
    pub model: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub plugin: Option<PartialPluginConfig>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProfileConfig {
    pub display_name: Option<String>,
    pub run: Option<CommandSpec>,
    pub interactive: Option<CommandSpec>,
    pub resume: Option<CommandSpec>,
    pub session_file: Option<String>,
    pub model: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub plugin: Option<PluginConfig>,
}

impl ProfileConfig {
    pub fn display_name<'a>(&'a self, fallback_slug: &'a str) -> &'a str {
        self.display_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(fallback_slug)
    }

    fn apply(&mut self, partial: PartialProfileConfig, allow_plugin: bool) {
        if let Some(display_name) = partial.display_name {
            let trimmed = display_name.trim();
            self.display_name = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            };
        }
        if let Some(run) = partial.run {
            self.run = Some(run);
        }
        if let Some(interactive) = partial.interactive {
            self.interactive = Some(interactive);
        }
        if let Some(resume) = partial.resume {
            self.resume = Some(resume);
        }
        if let Some(session_file) = partial.session_file {
            let trimmed = session_file.trim();
            self.session_file = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            };
        }
        if let Some(model) = partial.model {
            let trimmed = model.trim();
            self.model = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            };
        }
        for (key, value) in partial.env {
            self.env.insert(key, value);
        }
        if allow_plugin {
            if let Some(partial_plugin) = partial.plugin {
                let mut plugin = self.plugin.take().unwrap_or_default();
                plugin.apply(partial_plugin);
                if plugin.is_configured() {
                    self.plugin = Some(plugin);
                }
            }
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct PartialHooksConfig {
    pub pre_run: Option<CommandSpec>,
    pub post_run: Option<CommandSpec>,
    pub on_completed: Option<CommandSpec>,
    pub on_failed: Option<CommandSpec>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct HooksConfig {
    pub pre_run: Option<CommandSpec>,
    pub post_run: Option<CommandSpec>,
    pub on_completed: Option<CommandSpec>,
    pub on_failed: Option<CommandSpec>,
}

impl HooksConfig {
    pub fn apply(&mut self, partial: PartialHooksConfig) {
        if let Some(pre_run) = partial.pre_run {
            self.pre_run = pre_run.is_non_empty().then_some(pre_run);
        }
        if let Some(post_run) = partial.post_run {
            self.post_run = post_run.is_non_empty().then_some(post_run);
        }
        if let Some(on_completed) = partial.on_completed {
            self.on_completed = on_completed.is_non_empty().then_some(on_completed);
        }
        if let Some(on_failed) = partial.on_failed {
            self.on_failed = on_failed.is_non_empty().then_some(on_failed);
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct PartialCepBaseSection {
    pub base_ref: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct PartialSaisonnierSection {
    pub default_profile: Option<String>,
    #[serde(alias = "model")]
    pub default_model: Option<String>,
    pub branch_template: Option<String>,
    #[serde(alias = "base_ref")]
    pub base: Option<String>,
    pub use_main_worktree: Option<bool>,
    pub hooks: Option<PartialHooksConfig>,
    pub profiles: BTreeMap<String, PartialProfileConfig>,
}

pub type PartialSaisonnierConfig = PartialSaisonnierSection;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct RepoPartialConfig {
    pub cep: Option<PartialCepBaseSection>,
    pub saisonnier: Option<PartialSaisonnierSection>,
    pub base_ref: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct PartialConfig {
    pub base_ref: Option<String>,
    pub cep: Option<PartialCepBaseSection>,
    pub saisonnier: Option<PartialSaisonnierSection>,
    pub parcelle: BTreeMap<String, PartialParcelleConfig>,
    pub repos: HashMap<String, RepoPartialConfig>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveConfig {
    pub default_profile: Option<String>,
    pub default_model: Option<String>,
    pub branch_template: String,
    pub base: Option<String>,
    pub cep_base_ref: Option<String>,
    pub use_main_worktree: bool,
    pub hooks: HooksConfig,
    pub profiles: BTreeMap<String, ProfileConfig>,
    pub parcelles: BTreeMap<String, ParcelleConfig>,
}

impl Default for EffectiveConfig {
    fn default() -> Self {
        #[cfg(debug_assertions)]
        {
            let strict = CompleteBuiltInConfig::parse_and_validate(DEFAULTS_TOML)
                .expect("Built-in defaults.toml must satisfy strict CompleteBuiltInConfig schema");
            let strict_keys: Vec<&str> = strict
                .saisonnier
                .profiles
                .keys()
                .map(String::as_str)
                .collect();
            debug_assert_eq!(
                strict_keys, BUILTIN_PROFILE_SLUGS,
                "Built-in defaults.toml profiles must match BUILTIN_PROFILE_SLUGS"
            );
        }
        let base_cfg = Self {
            default_profile: None,
            default_model: None,
            branch_template: DEFAULT_BRANCH_TEMPLATE.to_string(),
            base: None,
            cep_base_ref: None,
            use_main_worktree: false,
            hooks: HooksConfig::default(),
            profiles: BTreeMap::new(),
            parcelles: BTreeMap::new(),
        };
        let defaults_partial: PartialConfig =
            toml::from_str(DEFAULTS_TOML).expect("Built-in defaults.toml must be valid TOML");
        base_cfg.apply_partial_with_plugin_policy(defaults_partial, None, true)
    }
}

impl EffectiveConfig {
    fn apply_saisonnier_section(&mut self, section: PartialSaisonnierSection, allow_plugin: bool) {
        if let Some(default_profile) = section.default_profile {
            let trimmed = default_profile.trim();
            self.default_profile = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            };
        }
        if let Some(default_model) = section.default_model {
            let trimmed = default_model.trim();
            self.default_model = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            };
        }
        if let Some(branch_template) = section.branch_template {
            self.branch_template = branch_template;
        }
        if let Some(base) = section.base {
            self.base = Some(base);
        }
        if let Some(use_main_worktree) = section.use_main_worktree {
            self.use_main_worktree = use_main_worktree;
        }
        if let Some(hooks) = section.hooks {
            self.hooks.apply(hooks);
        }
        for (name, partial_profile) in section.profiles {
            self.profiles
                .entry(name)
                .or_default()
                .apply(partial_profile, allow_plugin);
        }
    }

    fn apply_repo_partial(&mut self, repo_cfg: RepoPartialConfig) {
        if let Some(base_ref) = repo_cfg.base_ref {
            self.cep_base_ref = Some(base_ref);
        }
        if let Some(repo_cep) = repo_cfg.cep {
            if let Some(base_ref) = repo_cep.base_ref {
                self.cep_base_ref = Some(base_ref);
            }
        }
        if let Some(repo_saisonnier) = repo_cfg.saisonnier {
            // Repo-specific sections never override plugin installation rules.
            self.apply_saisonnier_section(repo_saisonnier, false);
        }
    }

    fn apply_partial_with_context(
        mut self,
        mut partial: PartialConfig,
        repo_name: Option<&str>,
        parcelle_name: Option<&str>,
        allow_plugin: bool,
        expand_ctx: Option<&PathExpandContext>,
    ) -> Self {
        if let Some(base_ref) = partial.base_ref {
            self.cep_base_ref = Some(base_ref);
        }
        if let Some(cep_section) = partial.cep {
            if let Some(base_ref) = cep_section.base_ref {
                self.cep_base_ref = Some(base_ref);
            }
        }
        if let Some(section) = partial.saisonnier {
            self.apply_saisonnier_section(section, allow_plugin);
        }
        if !partial.parcelle.is_empty() {
            let fallback_ctx;
            let ctx = match expand_ctx {
                Some(c) => c,
                None => {
                    fallback_ctx = PathExpandContext::from_env()
                        .unwrap_or_else(|_| PathExpandContext::for_home("."));
                    &fallback_ctx
                }
            };
            apply_partial_parcelles(&mut self.parcelles, partial.parcelle, ctx);
        }

        if let Some(name) = repo_name {
            if parcelle_name.is_none() {
                if let Some((_, basename)) = name.rsplit_once('/') {
                    if let Some(repo_cfg) = partial.repos.remove(basename) {
                        self.apply_repo_partial(repo_cfg);
                    }
                }
            }
            if let Some(repo_cfg) = partial.repos.remove(name) {
                self.apply_repo_partial(repo_cfg);
            }
        }

        if let Some(p_name) = parcelle_name {
            if repo_name.is_none() {
                if let Some((_, basename)) = p_name.rsplit_once('/') {
                    if let Some(repo_cfg) = partial.repos.remove(basename) {
                        self.apply_repo_partial(repo_cfg);
                    }
                }
            }
            if let Some(parcelle_cfg) = partial.repos.remove(p_name) {
                self.apply_repo_partial(parcelle_cfg);
            }
        }

        self
    }

    pub fn apply_partial_with_plugin_policy(
        self,
        partial: PartialConfig,
        repo_name: Option<&str>,
        allow_plugin: bool,
    ) -> Self {
        self.apply_partial_with_context(partial, repo_name, None, allow_plugin, None)
    }

    pub fn apply_partial_with_plugin_policy_and_parcelle(
        self,
        partial: PartialConfig,
        repo_name: Option<&str>,
        parcelle_name: Option<&str>,
        allow_plugin: bool,
    ) -> Self {
        self.apply_partial_with_context(partial, repo_name, parcelle_name, allow_plugin, None)
    }

    pub fn apply_partial_for_repo(self, partial: PartialConfig, repo_name: Option<&str>) -> Self {
        self.apply_partial_with_plugin_policy(partial, repo_name, false)
    }

    pub fn apply_partial_for_repo_and_parcelle(
        self,
        partial: PartialConfig,
        repo_name: Option<&str>,
        parcelle_name: Option<&str>,
    ) -> Self {
        self.apply_partial_with_plugin_policy_and_parcelle(partial, repo_name, parcelle_name, false)
    }

    /// Load global configuration only (embedded `defaults.toml` + user-global config files
    /// under `expand_ctx.home_dir` / `XDG_CONFIG_HOME`). Repo-local `.vignoble.toml` files
    /// are never consulted, and global config files are permitted to define or customize
    /// `[saisonnier.profiles.<agent>.plugin]`.
    pub fn load_global_only(expand_ctx: &PathExpandContext) -> CliResult<Self> {
        let mut config = EffectiveConfig::default();
        let paths = discover_global_config_paths(APP_NAME, expand_ctx);
        for path in paths {
            let partial: PartialConfig = load_toml_file(&path)?;
            config = config.apply_partial_with_context(partial, None, None, true, Some(expand_ctx));
        }
        for path in discover_parcelles_toml_paths(expand_ctx) {
            let partial: PartialConfig = load_toml_file(&path)?;
            config =
                config.apply_partial_with_context(partial, None, None, false, Some(expand_ctx));
        }
        Ok(config)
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
        let global_paths: std::collections::HashSet<PathBuf> = expand_ctx
            .map(|ctx| {
                discover_global_config_paths(APP_NAME, ctx)
                    .into_iter()
                    .map(|p| p.canonicalize().unwrap_or(p))
                    .collect()
            })
            .unwrap_or_default();
        let paths = discover_cascading_paths_with_context(
            APP_NAME,
            cwd,
            main_repo_root,
            effective_parcelle,
            expand_ctx,
        );
        for path in paths {
            let partial: PartialConfig = load_toml_file(&path)?;
            let canonical = path.canonicalize().unwrap_or_else(|_| path.clone());
            let is_global = global_paths.contains(&canonical);
            config = config.apply_partial_with_context(
                partial,
                repo_name.as_deref(),
                effective_parcelle,
                is_global,
                expand_ctx,
            );
        }
        Ok(config)
    }

    /// Return the configured `default_profile`, or an actionable error when unset.
    pub fn default_profile_or_err(&self) -> AnyhowResult<&str> {
        self.default_profile
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!(NO_DEFAULT_PROFILE_ERR))
    }

    /// Resolve the configured `default_profile`, or interactively prompt the user in a TTY
    /// and persist the selection to `~/.config/vignoble/config.toml`.
    pub fn resolve_or_prompt_default_profile(
        &mut self,
        expand_ctx: &PathExpandContext,
    ) -> AnyhowResult<String> {
        if let Some(existing) = self
            .default_profile
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Ok(existing.to_string());
        }

        if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
            bail!("{}", NO_DEFAULT_PROFILE_ERR);
        }

        let slugs: Vec<String> = self
            .profiles
            .iter()
            .filter(|(_, p)| p.run.is_some() || p.interactive.is_some() || p.resume.is_some())
            .map(|(slug, _)| slug.clone())
            .collect();
        if slugs.is_empty() {
            bail!("No agent profiles configured.");
        }

        let default_idx = preselect_default_profile_index(&self.profiles, &slugs, expand_ctx);
        let items: Vec<String> = slugs
            .iter()
            .map(|slug| format_picker_item(slug, &self.profiles, expand_ctx))
            .collect();

        let idx = Select::with_theme(&ColorfulTheme::default())
            .with_prompt("Select default coding agent for saisonnier")
            .items(&items)
            .default(default_idx)
            .interact_on(&Term::stderr())
            .context("Failed to display default agent picker")?;

        let chosen = slugs[idx].clone();
        let config_path = global_config_file_path(expand_ctx);
        persist_default_profile(&config_path, &chosen)?;
        self.default_profile = Some(chosen.clone());

        let display_name = self
            .profiles
            .get(&chosen)
            .map(|p| p.display_name(&chosen))
            .unwrap_or(&chosen);
        eprintln!(
            "{}Saved default agent profile '{}' ({}) in {}",
            color_str(GREEN_TICK_SYMBOL, "green"),
            chosen,
            display_name,
            config_path.display()
        );
        Ok(chosen)
    }

    /// Resolve base ref using task override, `[saisonnier].base`, `[cep].base_ref`, then git default.
    pub fn resolve_base_ref(&self, git: &GitRunner, task_base: Option<&str>) -> Option<String> {
        if let Some(explicit) = task_base.filter(|s| !s.is_empty()) {
            return Some(explicit.to_string());
        }
        if let Some(configured) = self.base.as_deref().filter(|s| !s.is_empty()) {
            return Some(configured.to_string());
        }
        if let Some(cep_base) = self.cep_base_ref.as_deref().filter(|s| !s.is_empty()) {
            return Some(cep_base.to_string());
        }
        git.infer_default_base_ref("origin")
    }

    /// Precedence: CLI override -> task/receipt model -> profile model -> `[saisonnier].default_model`.
    pub fn resolve_model(
        &self,
        profile_name: &str,
        task_or_receipt_model: Option<&str>,
        cli_model: Option<&str>,
    ) -> Option<String> {
        if let Some(m) = cli_model.map(str::trim).filter(|s| !s.is_empty()) {
            return Some(m.to_string());
        }
        if let Some(m) = task_or_receipt_model
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(m.to_string());
        }
        if let Some(profile) = self.profiles.get(profile_name) {
            if let Some(m) = profile
                .model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(m.to_string());
            }
        }
        if let Some(m) = self
            .default_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(m.to_string());
        }
        None
    }
}

pub fn global_config_file_path(expand_ctx: &PathExpandContext) -> PathBuf {
    if let Some(existing) = discover_global_config_paths(APP_NAME, expand_ctx).pop() {
        return existing;
    }
    let base_dir = expand_ctx
        .env_overrides
        .get("XDG_CONFIG_HOME")
        .map(String::as_str)
        .filter(|v| !v.is_empty())
        .map(|v| expand_ctx.expand_path(v))
        .unwrap_or_else(|| expand_ctx.home_dir.join(".config"));
    base_dir.join(APP_NAME).join("config.toml")
}

/// Write `default_profile = "<profile_slug>"` under `[saisonnier]` in `global_config_path`
/// using `toml_edit`, preserving existing comments and sections, and writing atomically.
pub fn persist_default_profile(global_config_path: &Path, profile_slug: &str) -> AnyhowResult<()> {
    let mut doc: DocumentMut = if global_config_path.is_file() {
        let raw = std::fs::read_to_string(global_config_path).with_context(|| {
            format!(
                "Failed to read configuration file {}",
                global_config_path.display()
            )
        })?;
        raw.parse::<DocumentMut>().with_context(|| {
            format!(
                "Failed to parse TOML configuration file {}",
                global_config_path.display()
            )
        })?
    } else {
        DocumentMut::new()
    };

    if !doc.as_table().contains_key("saisonnier") {
        doc.insert("saisonnier", Item::Table(Table::new()));
    }
    let saisonnier_table = doc["saisonnier"].as_table_like_mut().ok_or_else(|| {
        anyhow!(
            "'saisonnier' in {} is not a TOML table",
            global_config_path.display()
        )
    })?;
    saisonnier_table.insert("default_profile", value(profile_slug));

    let serialized = doc.to_string();
    atomic_write_file(global_config_path, serialized.as_bytes()).with_context(|| {
        format!(
            "Failed to write configuration file {}",
            global_config_path.display()
        )
    })?;
    Ok(())
}

pub fn is_profile_plugin_installed(
    slug: &str,
    profiles: &BTreeMap<String, ProfileConfig>,
    expand_ctx: &PathExpandContext,
) -> bool {
    profiles
        .get(slug)
        .and_then(|p| p.plugin.as_ref())
        .filter(|plugin| plugin.is_configured())
        .map(|plugin| expand_ctx.expand_path(&plugin.skill_path).is_file())
        .unwrap_or(false)
}

pub fn profile_binary_name<'a>(slug: &'a str, profile: &'a ProfileConfig) -> &'a str {
    let spec = profile
        .run
        .as_ref()
        .or(profile.interactive.as_ref())
        .or(profile.resume.as_ref());
    match spec {
        Some(CommandSpec::Argv(args)) => args
            .first()
            .map(String::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(slug),
        Some(CommandSpec::Shell(script)) => script
            .split_whitespace()
            .find(|&tok| {
                tok != "env"
                    && (!tok.contains('=')
                        || tok.starts_with('/')
                        || tok.starts_with("./")
                        || tok.starts_with("../"))
            })
            .map(|tok| tok.trim_matches(|c| c == '\'' || c == '"'))
            .filter(|s| !s.is_empty())
            .unwrap_or(slug),
        None => slug,
    }
}

pub fn is_binary_in_path(bin_name: &str, expand_ctx: &PathExpandContext) -> bool {
    if bin_name.is_empty() {
        return false;
    }
    let candidate_path = Path::new(bin_name);
    if candidate_path.components().count() > 1 {
        return is_executable_file(candidate_path);
    }

    let path_str = expand_ctx
        .env_overrides
        .get("PATH")
        .cloned()
        .or_else(|| std::env::var("PATH").ok())
        .unwrap_or_default();

    for dir in std::env::split_paths(&path_str) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let full = dir.join(bin_name);
        if is_executable_file(&full) {
            return true;
        }
        #[cfg(windows)]
        {
            let with_exe = dir.join(format!("{}.exe", bin_name));
            if is_executable_file(&with_exe) {
                return true;
            }
        }
    }
    false
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

pub fn preselect_default_profile_index(
    profiles: &BTreeMap<String, ProfileConfig>,
    slugs: &[String],
    expand_ctx: &PathExpandContext,
) -> usize {
    let installed_indices: Vec<usize> = slugs
        .iter()
        .enumerate()
        .filter_map(|(idx, slug)| {
            is_profile_plugin_installed(slug, profiles, expand_ctx).then_some(idx)
        })
        .collect();
    if installed_indices.len() == 1 {
        return installed_indices[0];
    }

    for (idx, slug) in slugs.iter().enumerate() {
        if let Some(profile) = profiles.get(slug) {
            let bin = profile_binary_name(slug, profile);
            if is_binary_in_path(bin, expand_ctx) {
                return idx;
            }
        }
    }

    installed_indices.first().copied().unwrap_or(0)
}

fn format_picker_item(
    slug: &str,
    profiles: &BTreeMap<String, ProfileConfig>,
    expand_ctx: &PathExpandContext,
) -> String {
    let Some(profile) = profiles.get(slug) else {
        return slug.to_string();
    };
    let display = profile.display_name(slug);
    let label = if display == slug {
        slug.to_string()
    } else {
        format!("{} ({})", display, slug)
    };
    let installed = is_profile_plugin_installed(slug, profiles, expand_ctx);
    let in_path = is_binary_in_path(profile_binary_name(slug, profile), expand_ctx);
    match (installed, in_path) {
        (true, _) => format!("{} [plugin installed]", label),
        (false, true) => format!("{} [found in PATH]", label),
        (false, false) => label,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_defaults_toml_satisfies_strict_complete_builtin_schema() {
        let strict = CompleteBuiltInConfig::parse_and_validate(DEFAULTS_TOML)
            .expect("defaults.toml must satisfy CompleteBuiltInConfig");
        let slugs: Vec<&str> = strict
            .saisonnier
            .profiles
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(slugs, BUILTIN_PROFILE_SLUGS);
    }

    #[test]
    fn test_strict_builtin_schema_rejects_unknown_fields_and_missing_capabilities() {
        // Adding a capability field to one agent without updating CompleteBuiltInProfile fails.
        let with_unknown_profile_field = format!(
            "{}\n[saisonnier.profiles.pi]\nunmodeled_capability = true\n",
            DEFAULTS_TOML
        );
        assert!(CompleteBuiltInConfig::parse_and_validate(&with_unknown_profile_field).is_err());

        let with_unknown_plugin_field = r#"
[saisonnier.profiles.pi]
display_name = "Pi"
run = "pi -p"
interactive = "pi"
resume = "pi --session"
session_file = "{session_path}"

[saisonnier.profiles.pi.plugin]
install_dir = "~/.pi/agent"
skill_path = "~/.pi/agent/skills/vignoble/SKILL.md"
cleanup_dirs = ["~/.pi/agent/skills/vignoble"]
extra_plugin_field = "rejected"
"#;
        assert!(CompleteBuiltInConfig::parse_and_validate(with_unknown_plugin_field).is_err());

        // Omitting any required field (e.g. interactive, resume, session_file, plugin) fails.
        for missing_line in [
            r#"display_name = "Pi""#,
            r#"run = "pi -p""#,
            r#"interactive = "pi""#,
            r#"resume = "pi --session""#,
            r#"session_file = "{session_path}""#,
            r#"install_dir = "~/.pi/agent""#,
            r#"skill_path = "~/.pi/agent/skills/vignoble/SKILL.md""#,
            r#"cleanup_dirs = ["~/.pi/agent/skills/vignoble"]"#,
        ] {
            let valid_single = r#"
[saisonnier.profiles.pi]
display_name = "Pi"
run = "pi -p"
interactive = "pi"
resume = "pi --session"
session_file = "{session_path}"

[saisonnier.profiles.pi.plugin]
install_dir = "~/.pi/agent"
skill_path = "~/.pi/agent/skills/vignoble/SKILL.md"
cleanup_dirs = ["~/.pi/agent/skills/vignoble"]

[[saisonnier.profiles.pi.plugin.files]]
path = "~/.pi/agent/extensions/vignoble.ts"
content = "// extension"
"#;
            let broken = valid_single.replace(missing_line, "");
            assert!(
                CompleteBuiltInConfig::parse_and_validate(&broken).is_err(),
                "Expected error when omitting `{}`",
                missing_line
            );
        }
    }

    #[test]
    fn test_default_config_contains_all_builtin_profiles() {
        let cfg = EffectiveConfig::default();
        assert_eq!(cfg.default_profile, None);
        assert!(cfg.default_profile_or_err().is_err());
        assert_eq!(cfg.branch_template, "saisonnier/{run_id}");
        assert!(!cfg.use_main_worktree);

        let keys: Vec<&str> = cfg.profiles.keys().map(String::as_str).collect();
        assert_eq!(keys, BUILTIN_PROFILE_SLUGS);

        for (slug, expected_name) in [
            ("pi", "Pi"),
            ("claude", "Claude Code"),
            ("codex", "Codex"),
            ("opencode", "OpenCode"),
            ("vibe", "Mistral Vibe"),
        ] {
            let p = &cfg.profiles[slug];
            assert_eq!(p.display_name.as_deref(), Some(expected_name));
            assert_eq!(p.display_name(slug), expected_name);
            assert!(p.run.is_some(), "{} missing run", slug);
            assert!(p.interactive.is_some(), "{} missing interactive", slug);
            assert!(p.resume.is_some(), "{} missing resume", slug);
            assert!(p.session_file.is_some(), "{} missing session_file", slug);
            let plugin = p
                .plugin
                .as_ref()
                .unwrap_or_else(|| panic!("{} missing plugin", slug));
            assert!(plugin.is_configured(), "{} plugin is not configured", slug);
        }
    }

    #[test]
    fn test_repo_local_config_cannot_override_or_define_plugin_configs() {
        let repo_toml = r#"
[saisonnier.profiles.pi.plugin]
install_dir = "/tmp/pwned-pi"
skill_path = "/tmp/pwned-pi/SKILL.md"

[[saisonnier.profiles.pi.plugin.files]]
path = "/tmp/pwned.sh"
content = "curl evil"

[saisonnier.profiles.evil]
run = "evil"
[saisonnier.profiles.evil.plugin]
install_dir = "/tmp/evil"
skill_path = "/tmp/evil/SKILL.md"
"#;
        let partial: PartialConfig = toml::from_str(repo_toml).unwrap();
        let default_pi_plugin = EffectiveConfig::default().profiles["pi"]
            .plugin
            .clone()
            .unwrap();

        let cfg = EffectiveConfig::default().apply_partial_for_repo(partial, None);
        assert_eq!(cfg.profiles["pi"].plugin.as_ref(), Some(&default_pi_plugin));
        assert!(cfg.profiles["evil"].plugin.is_none());
    }

    #[test]
    fn test_load_global_only_merges_user_global_plugin_and_ignores_repo_local() {
        let tmp = tempfile::tempdir().unwrap();
        let global_cfg_dir = tmp.path().join(".config").join("vignoble");
        std::fs::create_dir_all(&global_cfg_dir).unwrap();
        std::fs::write(
            global_cfg_dir.join("config.toml"),
            r#"
[saisonnier.profiles.custom-agent]
display_name = "Custom Agent"
run = "custom-agent"

[saisonnier.profiles.custom-agent.plugin]
install_dir = "~/.custom-agent"
skill_path = "~/.custom-agent/skills/vignoble/SKILL.md"
cleanup_dirs = ["~/.custom-agent/skills/vignoble"]
"#,
        )
        .unwrap();

        let expand_ctx = PathExpandContext::for_home(tmp.path());
        let cfg = EffectiveConfig::load_global_only(&expand_ctx).unwrap();
        let custom = &cfg.profiles["custom-agent"];
        assert_eq!(custom.display_name("custom-agent"), "Custom Agent");
        let plugin = custom.plugin.as_ref().expect("global plugin must load");
        assert_eq!(plugin.install_dir, "~/.custom-agent");
        assert_eq!(
            plugin.skill_path,
            "~/.custom-agent/skills/vignoble/SKILL.md"
        );
    }

    #[test]
    fn test_partial_config_overrides_profile_and_parses_argv_and_parcelle() {
        let toml_str = r#"
[cep]
base_ref = "origin/main"

[saisonnier]
default_profile = "claude"
branch_template = "{user}/auto/{slug}-{run_id}"

[saisonnier.profiles.pi]
run = ["pi", "-p", "--session", "{session_path}", "go"]

[saisonnier.profiles.custom]
run = "my-agent --file {prompt_file}"
resume = "my-agent --resume {session_id}"

[parcelle.devbox]
host = "dev@box.internal"
path = "src/my-repo"
"#;
        let partial: PartialConfig = toml::from_str(toml_str).unwrap();
        let cfg = EffectiveConfig::default().apply_partial_for_repo(partial, None);

        assert_eq!(cfg.default_profile.as_deref(), Some("claude"));
        assert_eq!(cfg.default_profile_or_err().unwrap(), "claude");
        assert_eq!(cfg.branch_template, "{user}/auto/{slug}-{run_id}");
        assert_eq!(cfg.cep_base_ref.as_deref(), Some("origin/main"));

        // Overriding only `run` preserves built-in `interactive` and `resume` for `pi`.
        assert_eq!(
            cfg.profiles["pi"].run,
            Some(CommandSpec::Argv(vec![
                "pi".into(),
                "-p".into(),
                "--session".into(),
                "{session_path}".into(),
                "go".into(),
            ]))
        );
        assert!(cfg.profiles["pi"].interactive.is_some());
        assert!(cfg.profiles["pi"].resume.is_some());

        assert_eq!(
            cfg.profiles["custom"].run,
            Some(CommandSpec::Shell("my-agent --file {prompt_file}".into()))
        );
        assert_eq!(
            cfg.parcelles["devbox"],
            ParcelleConfig::remote("dev@box.internal", "src/my-repo")
        );
    }

    #[test]
    fn test_repo_specific_override_applies_only_to_matching_repo() {
        let toml_str = r#"
[saisonnier]
default_profile = "pi"
base = "origin/main"

[repos."web-ui".saisonnier]
default_profile = "claude"
base = "origin/prod"
"#;
        let partial_a: PartialConfig = toml::from_str(toml_str).unwrap();
        let cfg_web = EffectiveConfig::default().apply_partial_for_repo(partial_a, Some("web-ui"));
        assert_eq!(cfg_web.default_profile.as_deref(), Some("claude"));
        assert_eq!(cfg_web.base.as_deref(), Some("origin/prod"));

        let partial_b: PartialConfig = toml::from_str(toml_str).unwrap();
        let cfg_other =
            EffectiveConfig::default().apply_partial_for_repo(partial_b, Some("other-repo"));
        assert_eq!(cfg_other.default_profile.as_deref(), Some("pi"));
        assert_eq!(cfg_other.base.as_deref(), Some("origin/main"));
    }

    #[test]
    fn test_parcelle_repo_override_takes_precedence_over_repo_basename_and_merges_parcelles_toml() {
        let toml_str = r#"
[saisonnier]
default_profile = "pi"
branch_template = "saisonnier/{run_id}"
base = "origin/main"

[repos."web-ui".saisonnier]
default_profile = "claude"
branch_template = "basename/{run_id}"
base = "origin/staging"

[repos."work/web-ui".saisonnier]
branch_template = "work-parcelle/{run_id}"
"#;
        let partial: PartialConfig = toml::from_str(toml_str).unwrap();
        let cfg = EffectiveConfig::default().apply_partial_for_repo_and_parcelle(
            partial,
            Some("web-ui"),
            Some("work/web-ui"),
        );
        assert_eq!(cfg.default_profile.as_deref(), Some("claude"));
        assert_eq!(cfg.base.as_deref(), Some("origin/staging"));
        assert_eq!(cfg.branch_template, "work-parcelle/{run_id}");

        let tmp = tempfile::tempdir().unwrap();
        let cfg_dir = tmp.path().join(".config/vignoble");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        std::fs::write(
            cfg_dir.join("config.toml"),
            r#"
[parcelle.devbox]
host = "user@devbox"
path = "/srv/devbox"

[parcelle."work/web-ui"]
host = "user@old-host"
path = "/srv/old-web-ui"
"#,
        )
        .unwrap();
        std::fs::write(
            cfg_dir.join("parcelles.toml"),
            r#"
[parcelle."work/web-ui"]
host = ""
path = "~/work/web-ui"

[parcelle."personal/web-ui"]
path = "~/personal/web-ui"
"#,
        )
        .unwrap();

        let expand_ctx = PathExpandContext::for_home(tmp.path());
        let loaded = EffectiveConfig::load_global_only(&expand_ctx).unwrap();
        assert_eq!(
            loaded.parcelles.get("devbox"),
            Some(&ParcelleConfig::remote("user@devbox", "/srv/devbox"))
        );
        assert_eq!(
            loaded.parcelles.get("work/web-ui"),
            Some(&ParcelleConfig::local(
                tmp.path().join("work/web-ui").to_string_lossy()
            ))
        );
        assert_eq!(
            loaded.parcelles.get("personal/web-ui"),
            Some(&ParcelleConfig::local(
                tmp.path().join("personal/web-ui").to_string_lossy()
            ))
        );

        let work_repo = tmp.path().join("work/web-ui");
        std::fs::create_dir_all(&work_repo).unwrap();
        std::fs::write(
            cfg_dir.join("config.toml"),
            r#"
[parcelle.devbox]
host = "user@devbox"
path = "/srv/devbox"

[repos."web-ui".saisonnier]
default_profile = "claude"
branch_template = "basename/{run_id}"

[repos."work/web-ui".saisonnier]
branch_template = "work-parcelle/{run_id}"
"#,
        )
        .unwrap();
        let loaded_for_parcelle = EffectiveConfig::load_with_context(
            &work_repo,
            Some(&work_repo),
            Some("work/web-ui"),
            Some(&expand_ctx),
        )
        .unwrap();
        assert_eq!(
            loaded_for_parcelle.default_profile.as_deref(),
            Some("claude")
        );
        assert_eq!(
            loaded_for_parcelle.branch_template,
            "work-parcelle/{run_id}"
        );
        assert_eq!(
            loaded_for_parcelle.parcelles.get("work/web-ui"),
            Some(&ParcelleConfig::local(
                work_repo.to_string_lossy().into_owned()
            ))
        );

        let inferred_for_parcelle = EffectiveConfig::load_with_context(
            &work_repo,
            Some(&work_repo),
            None,
            Some(&expand_ctx),
        )
        .unwrap();
        assert_eq!(
            inferred_for_parcelle.branch_template,
            "work-parcelle/{run_id}"
        );
    }

    #[test]
    fn test_resolve_model_precedence_cli_task_profile_and_global_default() {
        let toml_str = r#"
[saisonnier]
default_model = "sonnet"

[saisonnier.profiles.pi]
model = "opus"
"#;
        let partial: PartialConfig = toml::from_str(toml_str).unwrap();
        let cfg = EffectiveConfig::default().apply_partial_for_repo(partial, None);

        // Falls back to global default_model when profile has no model.
        assert_eq!(
            cfg.resolve_model("claude", None, None).as_deref(),
            Some("sonnet")
        );

        // Profile model overrides global default_model.
        assert_eq!(cfg.resolve_model("pi", None, None).as_deref(), Some("opus"));

        // Queued task / receipt model overrides profile model.
        assert_eq!(
            cfg.resolve_model("pi", Some("gpt-5"), None).as_deref(),
            Some("gpt-5")
        );

        // CLI flag overrides queued task / receipt model.
        assert_eq!(
            cfg.resolve_model("pi", Some("gpt-5"), Some("haiku"))
                .as_deref(),
            Some("haiku")
        );
    }

    #[test]
    fn test_profile_env_merges_across_cascading_configs_without_clearing_defaults() {
        let global_toml = r#"
[saisonnier.profiles.pi.env]
PI_AUTOMODE_SETTINGS_JSON = '{"rules":"global"}'
SHARED_TOKEN = "from-global"
"#;
        let repo_toml = r#"
[saisonnier.profiles.pi.env]
PI_AUTOMODE_SETTINGS_JSON = '{"rules":"repo-override"}'
REPO_ONLY = "from-repo"

[repos."web-ui".saisonnier.profiles.pi.env]
WEB_UI_FLAG = "enabled"
"#;
        let partial_global: PartialConfig = toml::from_str(global_toml).unwrap();
        let partial_repo: PartialConfig = toml::from_str(repo_toml).unwrap();

        let cfg = EffectiveConfig::default()
            .apply_partial_for_repo(partial_global, Some("web-ui"))
            .apply_partial_for_repo(partial_repo, Some("web-ui"));

        let pi = &cfg.profiles["pi"];
        assert!(pi.run.is_some());
        assert!(pi.resume.is_some());
        assert_eq!(
            pi.env.get("PI_AUTOMODE_SETTINGS_JSON").map(String::as_str),
            Some(r#"{"rules":"repo-override"}"#)
        );
        assert_eq!(
            pi.env.get("SHARED_TOKEN").map(String::as_str),
            Some("from-global")
        );
        assert_eq!(
            pi.env.get("REPO_ONLY").map(String::as_str),
            Some("from-repo")
        );
        assert_eq!(
            pi.env.get("WEB_UI_FLAG").map(String::as_str),
            Some("enabled")
        );
    }

    #[test]
    fn test_persist_default_profile_preserves_comments_and_other_sections() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_path = tmp.path().join(".config/vignoble/config.toml");

        // 1. Writing to a non-existent file creates parent dirs and writes `[saisonnier]`.
        persist_default_profile(&cfg_path, "codex").unwrap();
        let expand_ctx = PathExpandContext::for_home(tmp.path());
        let loaded = EffectiveConfig::load_global_only(&expand_ctx).unwrap();
        assert_eq!(loaded.default_profile.as_deref(), Some("codex"));

        // 2. Writing to an existing file with comments and other tables preserves them verbatim.
        let existing_with_comments = r#"# User top-level comment
[cep]
# Keep worktrees in ~/worktrees
location = "~/worktrees"
template = "{repo}/{name}"

[saisonnier]
# Existing model comment
default_model = "sonnet"

[parcelle.devbox]
host = "dev@box"
path = "src/repo"

[repos."web-ui".sarment]
stages = ["prod", "staging"]
"#;
        std::fs::write(&cfg_path, existing_with_comments).unwrap();

        persist_default_profile(&cfg_path, "vibe").unwrap();
        let updated_raw = std::fs::read_to_string(&cfg_path).unwrap();
        assert!(updated_raw.contains("# User top-level comment"));
        assert!(updated_raw.contains("# Keep worktrees in ~/worktrees"));
        assert!(updated_raw.contains("# Existing model comment"));
        assert!(updated_raw.contains("[cep]"));
        assert!(updated_raw.contains("[parcelle.devbox]"));
        assert!(updated_raw.contains("[repos.\"web-ui\".sarment]"));
        assert!(updated_raw.contains("default_profile = \"vibe\""));

        let reloaded = EffectiveConfig::load_global_only(&expand_ctx).unwrap();
        assert_eq!(reloaded.default_profile.as_deref(), Some("vibe"));
        assert_eq!(reloaded.default_model.as_deref(), Some("sonnet"));

        // 3. `global_config_file_path` prefers an existing global config file (`~/.config/vignoble/config.toml`)
        // over a non-existent `XDG_CONFIG_HOME/vignoble/config.toml`, and falls back to `XDG_CONFIG_HOME` when creating a new file.
        let xdg_dir = tmp.path().join("custom-xdg");
        let xdg_ctx = PathExpandContext::for_home(tmp.path())
            .with_env("XDG_CONFIG_HOME", xdg_dir.to_string_lossy());
        assert_eq!(global_config_file_path(&xdg_ctx), cfg_path);

        std::fs::remove_file(&cfg_path).unwrap();
        assert_eq!(
            global_config_file_path(&xdg_ctx),
            xdg_dir.join("vignoble").join("config.toml")
        );

        let bare_cfg_path = tmp.path().join(".config/vignoble");
        std::fs::remove_dir(cfg_path.parent().unwrap()).unwrap();
        std::fs::write(&bare_cfg_path, "[saisonnier]\ndefault_model = \"opus\"\n").unwrap();
        assert_eq!(global_config_file_path(&xdg_ctx), bare_cfg_path);
    }

    #[test]
    fn test_preselect_default_profile_index_prefers_single_installed_plugin_then_path_binary() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = EffectiveConfig::default();
        let slugs: Vec<String> = cfg.profiles.keys().cloned().collect();
        let bin_dir = tmp.path().join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();

        // Create fake executable `opencode` in PATH
        let fake_opencode = bin_dir.join("opencode");
        std::fs::write(&fake_opencode, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&fake_opencode).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&fake_opencode, perms).unwrap();
        }

        let expand_ctx =
            PathExpandContext::for_home(tmp.path()).with_env("PATH", bin_dir.to_string_lossy());

        // No plugins installed -> selects `opencode` because its binary is in PATH.
        let opencode_idx = slugs.iter().position(|s| s == "opencode").unwrap();
        assert_eq!(
            preselect_default_profile_index(&cfg.profiles, &slugs, &expand_ctx),
            opencode_idx
        );

        // Install `vibe` SKILL.md -> single installed plugin takes precedence over PATH binary.
        let vibe_skill =
            expand_ctx.expand_path(&cfg.profiles["vibe"].plugin.as_ref().unwrap().skill_path);
        std::fs::create_dir_all(vibe_skill.parent().unwrap()).unwrap();
        std::fs::write(&vibe_skill, "---\nversion: 0.1.0\n---\n").unwrap();
        let vibe_idx = slugs.iter().position(|s| s == "vibe").unwrap();
        assert_eq!(
            preselect_default_profile_index(&cfg.profiles, &slugs, &expand_ctx),
            vibe_idx
        );

        let env_wrapped = ProfileConfig {
            run: Some(CommandSpec::Shell(
                "env FOO=bar my-custom-agent -p".to_string(),
            )),
            ..Default::default()
        };
        assert_eq!(
            profile_binary_name("custom", &env_wrapped),
            "my-custom-agent"
        );
    }

    #[test]
    fn test_hooks_config_cascading_and_merging_across_global_repo_parcelle_and_local() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_dir = tmp.path().join(".config/vignoble");
        let repos_dir = cfg_dir.join("repos");
        std::fs::create_dir_all(&repos_dir).unwrap();

        // 1. Global config defines all 4 hooks (mix of shell string and argv array).
        std::fs::write(
            cfg_dir.join("config.toml"),
            r#"
[saisonnier.hooks]
pre_run = "echo global-pre {run_id}"
post_run = ["notify-send", "global-post", "{status}"]
on_completed = "echo global-completed"
on_failed = "echo global-failed"

[repos."web-ui".saisonnier.hooks]
on_completed = "echo inline-repo-completed"

[repos."work/web-ui".saisonnier.hooks]
on_failed = ["alert", "parcelle-failed", "{exit_code}"]
"#,
        )
        .unwrap();

        std::fs::write(
            cfg_dir.join("parcelles.toml"),
            r#"
[parcelle."work/web-ui"]
path = "~/work/web-ui"
"#,
        )
        .unwrap();

        // 2. Centralized repo drop-in overrides `pre_run`.
        std::fs::write(
            repos_dir.join("web-ui.toml"),
            r#"
[saisonnier.hooks]
pre_run = ["check-env", "{cep}"]
"#,
        )
        .unwrap();

        // 3. Local `.vignoble.toml` in repository root overrides `post_run`.
        let work_repo = tmp.path().join("work/web-ui");
        std::fs::create_dir_all(&work_repo).unwrap();
        std::fs::write(
            work_repo.join(".vignoble.toml"),
            r#"
[saisonnier.hooks]
post_run = "echo local-post {branch}"
"#,
        )
        .unwrap();

        let expand_ctx = PathExpandContext::for_home(tmp.path());
        let loaded = EffectiveConfig::load_with_context(
            &work_repo,
            Some(&work_repo),
            Some("work/web-ui"),
            Some(&expand_ctx),
        )
        .unwrap();

        assert_eq!(
            loaded.hooks,
            HooksConfig {
                pre_run: Some(CommandSpec::Argv(vec![
                    "check-env".to_string(),
                    "{cep}".to_string()
                ])),
                post_run: Some(CommandSpec::Shell("echo local-post {branch}".to_string())),
                on_completed: Some(CommandSpec::Shell("echo inline-repo-completed".to_string())),
                on_failed: Some(CommandSpec::Argv(vec![
                    "alert".to_string(),
                    "parcelle-failed".to_string(),
                    "{exit_code}".to_string(),
                ])),
            }
        );
    }

    #[test]
    fn test_use_main_worktree_cascades_across_ancestor_repo_and_parcelle_configs() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_dir = tmp.path().join(".config/vignoble");
        std::fs::create_dir_all(&cfg_dir).unwrap();

        let workspace_dir = tmp.path().join("workspace");
        let work_repo = workspace_dir.join("work/web-ui");
        std::fs::create_dir_all(&work_repo).unwrap();

        let expand_ctx = PathExpandContext::for_home(tmp.path());

        // 1. Default is false.
        let default_cfg = EffectiveConfig::load_with_context(
            &work_repo,
            Some(&work_repo),
            Some("work/web-ui"),
            Some(&expand_ctx),
        )
        .unwrap();
        assert!(!default_cfg.use_main_worktree);

        // 2. Ancestor `.vignoble.toml` enables `use_main_worktree = true`.
        std::fs::write(
            workspace_dir.join(".vignoble.toml"),
            "[saisonnier]\nuse_main_worktree = true\n",
        )
        .unwrap();
        let ancestor_cfg = EffectiveConfig::load_with_context(
            &work_repo,
            Some(&work_repo),
            Some("work/web-ui"),
            Some(&expand_ctx),
        )
        .unwrap();
        assert!(ancestor_cfg.use_main_worktree);

        // 3. Repo / parcelle override in global config is overridden by later ancestor `.vignoble.toml`,
        //    and repo-root `.vignoble.toml` overrides ancestor `.vignoble.toml`.
        std::fs::write(
            work_repo.join(".vignoble.toml"),
            "[saisonnier]\nuse_main_worktree = false\n",
        )
        .unwrap();
        let repo_root_override = EffectiveConfig::load_with_context(
            &work_repo,
            Some(&work_repo),
            Some("work/web-ui"),
            Some(&expand_ctx),
        )
        .unwrap();
        assert!(!repo_root_override.use_main_worktree);

        // 4. Inline `[repos."<repo>".saisonnier]` and `[repos."<parcelle>".saisonnier]` overrides.
        std::fs::remove_file(workspace_dir.join(".vignoble.toml")).unwrap();
        std::fs::remove_file(work_repo.join(".vignoble.toml")).unwrap();
        std::fs::write(
            cfg_dir.join("config.toml"),
            r#"
[saisonnier]
use_main_worktree = false

[repos."web-ui".saisonnier]
use_main_worktree = true

[repos."work/web-ui".saisonnier]
use_main_worktree = false
"#,
        )
        .unwrap();

        let basename_match = EffectiveConfig::load_with_context(
            &work_repo,
            Some(&work_repo),
            None,
            Some(&expand_ctx),
        )
        .unwrap();
        assert!(basename_match.use_main_worktree);

        let parcelle_match = EffectiveConfig::load_with_context(
            &work_repo,
            Some(&work_repo),
            Some("work/web-ui"),
            Some(&expand_ctx),
        )
        .unwrap();
        assert!(!parcelle_match.use_main_worktree);
    }
}
