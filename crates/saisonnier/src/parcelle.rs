use crate::config::EffectiveConfig;
use anyhow::{bail, Result};
use cli_core::{
    config::PathExpandContext,
    parcelle::{cwd_repo_key, resolve_parcelle_in_repo},
    ssh::{is_interrupt_exit_status, quote_remote_target_dir, run_ssh_interactive, shell_quote},
};

pub fn relay_command(
    config: &EffectiveConfig,
    parcelle_name: &str,
    saisonnier_args: &[String],
    stdin_payload: Option<&str>,
    allocate_tty: bool,
) -> Result<()> {
    let cwd = std::env::current_dir().ok();
    let expand_ctx = PathExpandContext::from_env().ok();
    let cwd_repo = cwd
        .as_deref()
        .and_then(|dir| cwd_repo_key(&config.parcelles, dir, expand_ctx.as_ref(), false));
    let resolution = resolve_parcelle_in_repo(
        &config.parcelles,
        parcelle_name,
        cwd.as_deref(),
        expand_ctx.as_ref(),
        cwd_repo.as_ref(),
    )?;
    let (resolved_name, parcelle) = (resolution.name, resolution.config);

    let Some(host) = parcelle
        .host
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty())
    else {
        bail!(
            "Parcelle '{}' is a local parcelle and cannot be relayed over SSH.",
            resolved_name
        );
    };

    let host_key = parcelle.host_key();
    let remote_cmd = build_remote_command(
        &parcelle.path,
        resolved_name,
        host_key.as_str(),
        saisonnier_args,
        console::colors_enabled(),
    );
    let status = run_ssh_interactive(
        host,
        &remote_cmd,
        stdin_payload.map(str::as_bytes),
        allocate_tty,
    )?;
    if !status.success() && !(allocate_tty && is_interrupt_exit_status(&status)) {
        bail!(
            "Remote saisonnier on parcelle '{}' exited with {}",
            resolved_name,
            status
        );
    }

    Ok(())
}

fn build_remote_command(
    path: &str,
    parcelle_name: &str,
    host_key: &str,
    saisonnier_args: &[String],
    force_color: bool,
) -> String {
    let quoted_args: Vec<String> = saisonnier_args.iter().map(|a| shell_quote(a)).collect();
    let color_prefix = if force_color { "CLICOLOR_FORCE=1 " } else { "" };
    format!(
        "cd {} && {}VIGNOBLE_PARCELLE={} VIGNOBLE_HOST_KEY={} saisonnier {}",
        quote_remote_target_dir(path),
        color_prefix,
        shell_quote(parcelle_name),
        shell_quote(host_key),
        quoted_args.join(" ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ParcelleConfig;

    #[test]
    fn test_unknown_parcelle_error_formatting_when_empty_and_when_configured() {
        let empty_cfg = EffectiveConfig::default();
        let err_empty = relay_command(&empty_cfg, "prod", &["list".to_string()], None, false)
            .unwrap_err()
            .to_string();
        assert!(err_empty.contains(
            "Unknown parcelle 'prod'. Configure [parcelle.prod] with 'host' and 'path' in ~/.config/vignoble/config.toml."
        ));

        let mut cfg = EffectiveConfig::default();
        cfg.parcelles.insert(
            "staging".to_string(),
            ParcelleConfig::remote("dev@staging", "/srv/repo"),
        );
        cfg.parcelles.insert(
            "devbox".to_string(),
            ParcelleConfig::remote("dev@box", "/home/dev/repo"),
        );
        let err_configured = relay_command(&cfg, "prod", &["list".to_string()], None, false)
            .unwrap_err()
            .to_string();
        assert_eq!(
            err_configured,
            "Unknown parcelle 'prod'. Configured parcelles: devbox, staging"
        );

        cfg.parcelles.insert(
            "local-web".to_string(),
            ParcelleConfig::local("/Users/dev/web-ui"),
        );
        let err_local = relay_command(&cfg, "local-web", &["list".to_string()], None, false)
            .unwrap_err()
            .to_string();
        assert!(err_local.contains("local parcelle"));

        // Relaying with the resolved name for a host that holds two repositories does not fail as ambiguous.
        let mut multi_host_cfg = EffectiveConfig::default();
        multi_host_cfg.parcelles.insert(
            "devbox/api".to_string(),
            ParcelleConfig {
                host: Some("dev@devbox".to_string()),
                path: "/srv/api".to_string(),
                repo: Some("github.com/DataDog/api".to_string()),
                host_alias: None,
            },
        );
        multi_host_cfg.parcelles.insert(
            "devbox/web-ui".to_string(),
            ParcelleConfig {
                host: None,
                path: "/Users/dev/web-ui".to_string(),
                repo: Some("github.com/DataDog/web-ui".to_string()),
                host_alias: Some("devbox".to_string()),
            },
        );
        let ambig_err = relay_command(
            &multi_host_cfg,
            "devbox",
            &["list".to_string()],
            None,
            false,
        )
        .unwrap_err()
        .to_string();
        assert!(
            ambig_err.contains("Ambiguous parcelle 'devbox'")
                && ambig_err.contains("devbox/api:, devbox/web-ui:"),
            "unexpected error: {ambig_err}"
        );

        let resolved_err = relay_command(
            &multi_host_cfg,
            "devbox/web-ui",
            &["list".to_string()],
            None,
            false,
        )
        .unwrap_err()
        .to_string();
        assert!(
            resolved_err.contains("Parcelle 'devbox/web-ui' is a local parcelle"),
            "expected resolved parcelle name to bypass host ambiguity, got: {resolved_err}"
        );
    }

    #[test]
    fn test_build_remote_command_escapes_path_and_arguments() {
        let args = vec![
            "edit".to_string(),
            "20261127-123".to_string(),
            "--prompt".to_string(),
            "Fix 'auth' & spaces".to_string(),
        ];
        let cmd = build_remote_command(
            "/home/user/my repo",
            "devbox/web-ui",
            "devbox",
            &args,
            false,
        );
        assert_eq!(
            cmd,
            "cd '/home/user/my repo' && VIGNOBLE_PARCELLE='devbox/web-ui' VIGNOBLE_HOST_KEY='devbox' saisonnier 'edit' '20261127-123' '--prompt' 'Fix '\\''auth'\\'' & spaces'"
        );

        let color_cmd =
            build_remote_command("/home/user/my repo", "devbox/web-ui", "devbox", &args, true);
        assert_eq!(
            color_cmd,
            "cd '/home/user/my repo' && CLICOLOR_FORCE=1 VIGNOBLE_PARCELLE='devbox/web-ui' VIGNOBLE_HOST_KEY='devbox' saisonnier 'edit' '20261127-123' '--prompt' 'Fix '\\''auth'\\'' & spaces'"
        );

        let tilde_cmd = build_remote_command(
            "~/projects/my repo",
            "devbox/web-ui",
            "devbox",
            &["list".to_string()],
            false,
        );
        assert_eq!(
            tilde_cmd,
            "cd \"$HOME\"/'projects/my repo' && VIGNOBLE_PARCELLE='devbox/web-ui' VIGNOBLE_HOST_KEY='devbox' saisonnier 'list'"
        );

        let cancel_args = crate::commands::cancel::build_forwarded_cancel_args(
            &crate::commands::cancel::CancelArgs {
                targets: vec!["syrah".to_string()],
                filter: vec!["feature:auth".to_string()],
                no_release: true,
                release: false,
                no_tick: true,
                parcelle: Some("devbox".to_string()),
            },
        );
        let cancel_cmd = build_remote_command("/srv/repo", "devbox", "devbox", &cancel_args, false);
        assert_eq!(
            cancel_cmd,
            "cd '/srv/repo' && VIGNOBLE_PARCELLE='devbox' VIGNOBLE_HOST_KEY='devbox' saisonnier 'cancel' '--no-release' '--no-tick' '--filter' 'feature:auth' '--' 'syrah'"
        );
    }
}
