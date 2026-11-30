use crate::{config::EffectiveConfig, template::shell_quote};
use anyhow::{bail, Context, Result};
use std::io::Write;
use std::process::{Command, Stdio};

pub fn relay_command(
    config: &EffectiveConfig,
    parcelle_name: &str,
    saisonnier_args: &[String],
    stdin_payload: Option<&str>,
    allocate_tty: bool,
) -> Result<()> {
    let Some(parcelle) = config.parcelles.get(parcelle_name) else {
        if config.parcelles.is_empty() {
            bail!(
                "Unknown parcelle '{}'. Configure [parcelle.{}] with 'host' and 'path' in ~/.config/vignoble/config.toml.",
                parcelle_name,
                parcelle_name
            );
        }
        let mut names: Vec<&str> = config.parcelles.keys().map(String::as_str).collect();
        names.sort();
        bail!(
            "Unknown parcelle '{}'. Configured parcelles: {}",
            parcelle_name,
            names.join(", ")
        );
    };

    let Some(host) = parcelle
        .host
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty())
    else {
        bail!(
            "Parcelle '{}' is a local parcelle and cannot be relayed over SSH.",
            parcelle_name
        );
    };

    let remote_cmd = build_remote_command(&parcelle.path, saisonnier_args);

    let mut cmd = Command::new("ssh");
    if allocate_tty {
        cmd.arg("-t");
    }
    cmd.arg(host).arg(&remote_cmd);

    if let Some(payload) = stdin_payload {
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        let mut child = cmd
            .spawn()
            .with_context(|| format!("Failed to spawn ssh to '{}'", host))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(payload.as_bytes())?;
        }
        let status = child.wait()?;
        if !status.success() {
            bail!(
                "Remote saisonnier on parcelle '{}' exited with {}",
                parcelle_name,
                status
            );
        }
    } else {
        let status = cmd
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()
            .with_context(|| format!("Failed to execute ssh to '{}'", host))?;
        if !status.success() {
            bail!(
                "Remote saisonnier on parcelle '{}' exited with {}",
                parcelle_name,
                status
            );
        }
    }

    Ok(())
}

fn build_remote_command(path: &str, saisonnier_args: &[String]) -> String {
    let quoted_args: Vec<String> = saisonnier_args.iter().map(|a| shell_quote(a)).collect();
    format!(
        "cd {} && saisonnier {}",
        shell_quote(path),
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
    }

    #[test]
    fn test_build_remote_command_escapes_path_and_arguments() {
        let args = vec![
            "edit".to_string(),
            "20261127-123".to_string(),
            "--prompt".to_string(),
            "Fix 'auth' & spaces".to_string(),
        ];
        let cmd = build_remote_command("/home/user/my repo", &args);
        assert_eq!(
            cmd,
            "cd '/home/user/my repo' && saisonnier 'edit' '20261127-123' '--prompt' 'Fix '\\''auth'\\'' & spaces'"
        );
    }
}
