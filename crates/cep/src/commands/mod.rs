pub mod cd;
pub mod claim;
pub mod create;
pub mod detach;
pub mod list;
pub mod main_wt;
pub mod release;
pub mod remove;

use crate::config::EffectiveConfig;
use anyhow::{bail, Result};
use cli_core::config::PathExpandContext;
use git_core::GitRunner;
use std::path::{Path, PathBuf};

pub const SAISONNIER_ENV_VAR: &str = "VIGNOBLE_SAISONNIER";
pub const SAISONNIER_INTERNAL_ENV_VAR: &str = "VIGNOBLE_SAISONNIER_INTERNAL";

/// Prevent agent subprocesses from mutating worktree lifecycle inside a managed saisonnier session.
pub fn ensure_not_managed_saisonnier(cmd: &str) -> Result<()> {
    let managed = std::env::var(SAISONNIER_ENV_VAR).as_deref() == Ok("1");
    let internal = std::env::var(SAISONNIER_INTERNAL_ENV_VAR).as_deref() == Ok("1");
    if managed && !internal {
        bail!(
            "Cannot run 'cep {}' inside a managed saisonnier session (VIGNOBLE_SAISONNIER=1); saisonnier manages worktree lifecycle automatically.",
            cmd
        );
    }
    Ok(())
}

pub struct ExecutionContext {
    pub git: GitRunner,
    pub main_repo_root: PathBuf,
    pub config: EffectiveConfig,
}

impl ExecutionContext {
    pub fn load(target_dir: &Path, parcelle_name: Option<&str>, debug: bool) -> Result<Self> {
        let expand_ctx = PathExpandContext::from_env().ok();
        Self::load_with_context(target_dir, parcelle_name, expand_ctx.as_ref(), debug)
    }

    pub fn load_with_context(
        target_dir: &Path,
        parcelle_name: Option<&str>,
        expand_ctx: Option<&PathExpandContext>,
        debug: bool,
    ) -> Result<Self> {
        let git = GitRunner::new(target_dir, debug);
        let main_repo_root = git.main_repo_root()?;
        let main_repo_root = main_repo_root.canonicalize().unwrap_or(main_repo_root);
        let config = EffectiveConfig::load_with_context(
            target_dir,
            Some(&main_repo_root),
            parcelle_name,
            expand_ctx,
        )?;
        Ok(Self {
            git,
            main_repo_root,
            config,
        })
    }
}
