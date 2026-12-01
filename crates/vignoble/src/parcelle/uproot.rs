use anyhow::Result;
use clap::Args;
use cli_core::{
    config::PathExpandContext,
    error::CliError,
    parcelle::{
        default_parcelles_toml_path, discover_parcelles_toml_paths, load_registered_parcelles,
        remove_parcelle_from_toml_file, resolve_parcelle_with_context,
    },
    ui::{color_str, GREEN_TICK_SYMBOL},
};
use std::env;

#[derive(Args, Debug, Clone)]
pub struct UprootArgs {
    /// Name, short name, local repository path, or remote '[user@]host:path' of the parcelle to remove from parcelles.toml (defaults to '.')
    #[arg(default_value = ".")]
    pub parcelle: String,
}

pub fn execute(args: &UprootArgs) -> Result<()> {
    let cwd = env::current_dir()?;
    let expand_ctx = PathExpandContext::from_env()?;
    let registered = load_registered_parcelles(&expand_ctx)?;
    let (resolved_name, _) =
        resolve_parcelle_with_context(&registered, &args.parcelle, Some(&cwd), Some(&expand_ctx))?;
    let resolved_name = resolved_name.to_string();

    let mut candidate_files = discover_parcelles_toml_paths(&expand_ctx);
    let default_file = default_parcelles_toml_path(&expand_ctx);
    if !candidate_files.contains(&default_file) {
        candidate_files.push(default_file);
    }

    let mut removed = false;
    for file_path in candidate_files {
        if remove_parcelle_from_toml_file(&file_path, &resolved_name)? {
            removed = true;
        }
    }

    if !removed {
        return Err(CliError::Parcelle(format!(
            "Parcelle '{resolved_name}' is defined statically in config.toml rather than parcelles.toml. Edit ~/.config/vignoble/config.toml to remove [parcelle.\"{resolved_name}\"]."
        ))
        .into());
    }

    println!(
        "{}Uprooted parcelle {}",
        color_str(GREEN_TICK_SYMBOL, "green"),
        color_str(&resolved_name, "cyan")
    );

    if load_registered_parcelles(&expand_ctx)?.contains_key(&resolved_name) {
        eprintln!(
            "Note: Parcelle '{resolved_name}' still has a static definition in ~/.config/vignoble/config.toml."
        );
    }

    Ok(())
}
