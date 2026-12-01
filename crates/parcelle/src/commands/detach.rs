use super::{
    build_local_cep_context, parse_required_parcelle_cep_target, resolve_target_parcelle,
    run_remote_cep_background,
};
use anyhow::Result;
use cep::commands::{
    detach::{self as cep_detach, DetachArgs as CepDetachArgs},
    ensure_not_managed_saisonnier,
};
use clap::Args;
use cli_core::{
    config::PathExpandContext,
    ui::{color_str, GREEN_TICK_SYMBOL},
};
use std::env;

#[derive(Args, Debug, Clone)]
pub struct DetachArgs {
    /// Target worktree in '<parcelle>:<cep>' format (e.g. 'web-ui:syrah' or 'devbox/web-ui:syrah')
    pub target: String,
}

pub fn execute(args: &DetachArgs, debug: bool) -> Result<()> {
    ensure_not_managed_saisonnier("detach")?;
    let (parcelle_query, cep) = parse_required_parcelle_cep_target(&args.target, "detach")?;
    let cwd = env::current_dir()?;
    let expand_ctx = PathExpandContext::from_env()?;
    let (parcelle_name, parcelle_cfg) =
        resolve_target_parcelle(parcelle_query, &cwd, &expand_ctx, debug)?;

    if let Some(host) = parcelle_cfg
        .host
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty())
    {
        let cep_args = vec!["detach".to_string(), cep.to_string()];
        let output =
            run_remote_cep_background(host, &parcelle_name, &parcelle_cfg.path, &cep_args, debug)?;
        if !output.stderr.is_empty() {
            eprint!("{}", output.stderr_lossy());
        }
        let stdout = output.stdout_lossy();
        if !stdout.trim().is_empty() {
            print!("{stdout}");
        } else {
            println!(
                "{}Detached HEAD in worktree {}",
                color_str(GREEN_TICK_SYMBOL, "green"),
                color_str(cep, "cyan")
            );
        }
        return Ok(());
    }

    let ctx = build_local_cep_context(&parcelle_cfg, &expand_ctx, debug)?;
    cep_detach::execute(
        &ctx,
        &CepDetachArgs {
            target: Some(cep.to_string()),
            parcelle: None,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::build_remote_cep_command;

    #[test]
    fn test_parse_required_target_and_remote_detach_command() {
        let (p, c) = parse_required_parcelle_cep_target("devbox/web-ui:syrah", "detach").unwrap();
        assert_eq!(p, "devbox/web-ui");
        assert_eq!(c, "syrah");

        assert!(parse_required_parcelle_cep_target("web-ui", "detach").is_err());
        assert!(parse_required_parcelle_cep_target("web-ui:", "detach").is_err());
        assert!(parse_required_parcelle_cep_target(":syrah", "detach").is_err());
        assert!(parse_required_parcelle_cep_target("web-ui:-bad", "detach").is_err());

        let cmd = build_remote_cep_command(
            "/srv/web-ui",
            &["detach".to_string(), "syrah".to_string()],
            false,
        );
        assert_eq!(cmd, "cd '/srv/web-ui' && cep 'detach' 'syrah'");
    }
}
