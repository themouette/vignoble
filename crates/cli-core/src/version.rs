use crate::error::{CliError, Result};
use semver::Version;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const REPO_OWNER: &str = "themouette";
pub const REPO_NAME: &str = "vignoble";
pub const SUITE_VERSION: &str = env!("SUITE_VERSION");
pub const API_VERSION: u32 = 1;
pub const SUITE_SUBTOOLS: &[&str] = &["sarment", "cep", "saisonnier"];

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum BuildFlavor {
    Release,
    Dev,
    Debug,
}

impl BuildFlavor {
    /// Detect `-dev` or `-debug` flavor from the executable stem or `target/{release,debug}` directory.
    pub fn detect(path: &Path) -> Option<Self> {
        if let Some(stem) = file_stem_without_exe(path) {
            if stem.ends_with("-dev") {
                return Some(Self::Dev);
            }
            if stem.ends_with("-debug") {
                return Some(Self::Debug);
            }
        }
        let parent = path.parent()?;
        let grandparent = parent.parent()?;
        if grandparent.file_name().and_then(|s| s.to_str()) != Some("target") {
            return None;
        }
        match parent.file_name().and_then(|s| s.to_str()) {
            Some("release") => Some(Self::Dev),
            Some("debug") => Some(Self::Debug),
            _ => None,
        }
    }

    /// Infer build flavor from the executable path, defaulting to `BuildFlavor::Release`.
    pub fn from_exe_path(exe_path: &Path) -> Self {
        Self::detect(exe_path).unwrap_or(Self::Release)
    }

    pub fn suffix(self) -> &'static str {
        match self {
            Self::Release => "",
            Self::Dev => "-dev",
            Self::Debug => "-debug",
        }
    }
}

fn file_stem_without_exe(path: &Path) -> Option<&str> {
    let raw = path.to_str()?;
    let file_name = raw.rsplit(['/', '\\']).next()?;
    if file_name.is_empty() {
        return None;
    }
    Some(file_name.strip_suffix(".exe").unwrap_or(file_name))
}

fn strip_flavor_suffix(stem: &str) -> &str {
    stem.strip_suffix("-dev")
        .or_else(|| stem.strip_suffix("-debug"))
        .unwrap_or(stem)
}

/// Extract the invoked binary stem from `argv[0]`, stripping `.exe` and `-dev` / `-debug` suffixes.
pub fn invoked_tool_name(arg0: &Path) -> Option<&str> {
    file_stem_without_exe(arg0).map(strip_flavor_suffix)
}

/// Resolve the executable path for `subtool` while preserving `-dev` and `-debug` build flavors.
pub fn resolve_suite_subtool_exe(
    current_exe: Option<&Path>,
    arg0: Option<&Path>,
    subtool: &str,
) -> PathBuf {
    let flavor_suffix = arg0
        .and_then(BuildFlavor::detect)
        .or_else(|| current_exe.and_then(BuildFlavor::detect))
        .unwrap_or(BuildFlavor::Release)
        .suffix();

    if let Some(exe) = current_exe {
        if let Some(stem) = file_stem_without_exe(exe) {
            if let Some((_base, hash)) = stem.rsplit_once('-') {
                if hash.len() == 16 && hash.chars().all(|c| c.is_ascii_hexdigit()) {
                    for ancestor in exe.ancestors().skip(1) {
                        for candidate_base in [subtool, "vignoble"] {
                            let candidate = ancestor.join(format!(
                                "{}{}",
                                candidate_base,
                                std::env::consts::EXE_SUFFIX
                            ));
                            if candidate.is_file() {
                                return candidate;
                            }
                        }
                    }
                }
            }

            let base = strip_flavor_suffix(stem);
            if base == subtool || base == "vignoble" {
                return exe.to_path_buf();
            }
        }

        if let Some(parent) = exe.parent() {
            let subtool_sibling = parent.join(format!(
                "{}{}{}",
                subtool,
                flavor_suffix,
                std::env::consts::EXE_SUFFIX
            ));
            if subtool_sibling.is_file() {
                return subtool_sibling;
            }

            let vignoble_sibling = parent.join(format!(
                "vignoble{}{}",
                flavor_suffix,
                std::env::consts::EXE_SUFFIX
            ));
            if vignoble_sibling.is_file() {
                return vignoble_sibling;
            }
        }
    }

    PathBuf::from(format!("{}{}", subtool, flavor_suffix))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum VersionDrift {
    UpToDate,
    RemoteBehind {
        remote_version: String,
        local_version: String,
    },
    IncompatibleApi {
        remote_api: u32,
        local_api: u32,
        remote_newer: bool,
    },
    LegacyRemote,
}

impl VersionDrift {
    pub fn is_compatible(&self) -> bool {
        matches!(self, Self::UpToDate | Self::RemoteBehind { .. })
    }

    pub fn drift_badge(&self) -> Option<String> {
        match self {
            Self::RemoteBehind {
                remote_version,
                local_version,
            } => Some(format!(
                "v{} → v{} available",
                remote_version.trim_start_matches('v'),
                local_version.trim_start_matches('v')
            )),
            _ => None,
        }
    }

    pub fn error_message(&self, parcelle_name: &str) -> Option<String> {
        match self {
            Self::LegacyRemote => Some(format!(
                "Remote vignoble is outdated — run 'vignoble update --parcelle {parcelle_name}'"
            )),
            Self::IncompatibleApi {
                remote_api,
                local_api,
                remote_newer: false,
            } => Some(format!(
                "Incompatible remote vignoble api_version {remote_api} (local: {local_api}) — run 'vignoble update --parcelle {parcelle_name}'"
            )),
            Self::IncompatibleApi {
                remote_api,
                local_api,
                remote_newer: true,
            } => Some(format!(
                "Remote vignoble api_version {remote_api} is newer than local ({local_api}) — run 'vignoble update'"
            )),
            Self::UpToDate | Self::RemoteBehind { .. } => None,
        }
    }
}

/// Return the target platform identifier used in GitHub release asset names.
pub fn current_platform() -> Result<String> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Ok("macos-aarch64".to_string()),
        ("macos", "x86_64") => Ok("macos-x86_64".to_string()),
        ("linux", "aarch64") => Ok("linux-aarch64".to_string()),
        ("linux", "x86_64") => Ok("linux-x86_64".to_string()),
        (os, arch) => Err(CliError::UpdateError(format!(
            "Unsupported platform: {}-{}",
            os, arch
        ))),
    }
}

pub fn is_newer_version(current_version: &str, candidate_version: &str) -> bool {
    let clean_current = current_version
        .trim()
        .trim_start_matches('v')
        .split('-')
        .next()
        .unwrap_or(current_version);
    let clean_candidate = candidate_version
        .trim()
        .trim_start_matches('v')
        .split('-')
        .next()
        .unwrap_or(candidate_version);
    match (
        Version::parse(clean_current),
        Version::parse(clean_candidate),
    ) {
        (Ok(current), Ok(latest)) => latest > current,
        _ => false,
    }
}

/// Classify version compatibility between local and remote `vignoble` builds.
pub fn compare_remote_version(
    local_version: &str,
    local_api: u32,
    remote_version: Option<&str>,
    remote_api: Option<u32>,
) -> VersionDrift {
    let Some(remote_api) = remote_api else {
        return VersionDrift::LegacyRemote;
    };
    let Some(remote_ver) = remote_version
        .map(str::trim)
        .filter(|v| !v.trim_start_matches('v').is_empty())
    else {
        return VersionDrift::LegacyRemote;
    };

    if remote_api != local_api {
        return VersionDrift::IncompatibleApi {
            remote_api,
            local_api,
            remote_newer: remote_api > local_api,
        };
    }

    if is_newer_version(remote_ver, local_version) {
        return VersionDrift::RemoteBehind {
            remote_version: remote_ver.trim_start_matches('v').to_string(),
            local_version: local_version.trim().trim_start_matches('v').to_string(),
        };
    }

    VersionDrift::UpToDate
}

/// Detect stderr from a remote `vignoble` binary that lacks the `api` subcommand.
pub fn is_legacy_api_stderr(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("unknown command 'api'")
        || lower.contains("unrecognized subcommand 'api'")
        || lower.contains("invalid subcommand 'api'")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_current_platform() {
        let platform = current_platform().unwrap();
        assert!(matches!(
            platform.as_str(),
            "macos-aarch64" | "macos-x86_64" | "linux-aarch64" | "linux-x86_64"
        ));
    }

    #[test]
    fn test_is_newer_version() {
        assert!(is_newer_version("0.1.0", "0.2.0"));
        assert!(is_newer_version("v0.1.0", "v0.2.0"));
        assert!(is_newer_version("0.1.0-dev+abc1234", "0.1.1"));
        assert!(is_newer_version("v0.1.0-dev+abc1234", "v0.1.1-dev+def5678"));
        assert!(!is_newer_version("0.2.0", "0.1.0"));
        assert!(!is_newer_version("0.2.0", "0.2.0"));
        assert!(!is_newer_version("0.2.0", "invalid"));
    }

    #[test]
    fn test_compare_remote_version_classifies_compatible_behind_ahead_and_equal() {
        let equal = compare_remote_version("0.4.2", API_VERSION, Some("0.4.2"), Some(API_VERSION));
        assert_eq!(equal, VersionDrift::UpToDate);
        assert!(equal.is_compatible());
        assert_eq!(equal.drift_badge(), None);
        assert_eq!(equal.error_message("devbox/web-ui"), None);

        let remote_behind =
            compare_remote_version("v0.4.2", API_VERSION, Some("v0.4.0"), Some(API_VERSION));
        assert_eq!(
            remote_behind,
            VersionDrift::RemoteBehind {
                remote_version: "0.4.0".to_string(),
                local_version: "0.4.2".to_string(),
            }
        );
        assert!(remote_behind.is_compatible());
        assert_eq!(
            remote_behind.drift_badge().as_deref(),
            Some("v0.4.0 → v0.4.2 available")
        );
        assert_eq!(remote_behind.error_message("devbox/web-ui"), None);

        let remote_ahead =
            compare_remote_version("0.4.2", API_VERSION, Some("0.5.0"), Some(API_VERSION));
        assert_eq!(remote_ahead, VersionDrift::UpToDate);
        assert!(remote_ahead.is_compatible());
        assert_eq!(remote_ahead.drift_badge(), None);
    }

    #[test]
    fn test_compare_remote_version_classifies_incompatible_api_and_legacy_remote() {
        let remote_older_api = compare_remote_version("0.5.0", 2, Some("0.4.0"), Some(1));
        assert_eq!(
            remote_older_api,
            VersionDrift::IncompatibleApi {
                remote_api: 1,
                local_api: 2,
                remote_newer: false,
            }
        );
        assert!(!remote_older_api.is_compatible());
        assert_eq!(
            remote_older_api.error_message("devbox/web-ui").as_deref(),
            Some(
                "Incompatible remote vignoble api_version 1 (local: 2) — run 'vignoble update --parcelle devbox/web-ui'"
            )
        );

        let remote_newer_api = compare_remote_version("0.4.2", 1, Some("0.6.0"), Some(2));
        assert_eq!(
            remote_newer_api,
            VersionDrift::IncompatibleApi {
                remote_api: 2,
                local_api: 1,
                remote_newer: true,
            }
        );
        assert!(!remote_newer_api.is_compatible());
        assert_eq!(
            remote_newer_api.error_message("devbox/web-ui").as_deref(),
            Some("Remote vignoble api_version 2 is newer than local (1) — run 'vignoble update'")
        );

        let missing_api = compare_remote_version("0.4.2", 1, Some("0.3.0"), None);
        assert_eq!(missing_api, VersionDrift::LegacyRemote);
        assert!(!missing_api.is_compatible());
        assert_eq!(
            missing_api.error_message("devbox/web-ui").as_deref(),
            Some("Remote vignoble is outdated — run 'vignoble update --parcelle devbox/web-ui'")
        );

        let missing_version = compare_remote_version("0.4.2", 1, None, Some(1));
        assert_eq!(missing_version, VersionDrift::LegacyRemote);

        let empty_version = compare_remote_version("0.4.2", 1, Some("  "), Some(1));
        assert_eq!(empty_version, VersionDrift::LegacyRemote);
    }

    #[test]
    fn test_is_legacy_api_stderr_detects_missing_api_subcommand() {
        assert!(is_legacy_api_stderr(
            "error: unrecognized subcommand 'api'\n\nUsage: vignoble [COMMAND]"
        ));
        assert!(is_legacy_api_stderr("Unknown command 'api'"));
        assert!(is_legacy_api_stderr("error: invalid subcommand 'api'"));
        assert!(!is_legacy_api_stderr("Permission denied (publickey)."));
    }

    #[test]
    fn test_build_flavor_and_invoked_tool_name() {
        assert_eq!(
            BuildFlavor::from_exe_path(Path::new("/repo/target/release/vignoble")),
            BuildFlavor::Dev
        );
        assert_eq!(
            BuildFlavor::from_exe_path(Path::new("/repo/target/debug/vignoble")),
            BuildFlavor::Debug
        );
        assert_eq!(
            BuildFlavor::from_exe_path(Path::new("/Users/dev/.local/bin/vignoble")),
            BuildFlavor::Release
        );
        assert_eq!(
            BuildFlavor::from_exe_path(Path::new("/Users/dev/.local/bin/cep-dev")),
            BuildFlavor::Dev
        );
        assert_eq!(
            BuildFlavor::from_exe_path(Path::new("C:\\Users\\dev\\bin\\cep-debug.exe")),
            BuildFlavor::Debug
        );
        assert_eq!(BuildFlavor::Release.suffix(), "");
        assert_eq!(BuildFlavor::Dev.suffix(), "-dev");
        assert_eq!(BuildFlavor::Debug.suffix(), "-debug");

        assert_eq!(
            invoked_tool_name(Path::new("/Users/dev/.local/bin/cep")),
            Some("cep")
        );
        assert_eq!(
            invoked_tool_name(Path::new("/Users/dev/.local/bin/cep-dev")),
            Some("cep")
        );
        assert_eq!(
            invoked_tool_name(Path::new("/Users/dev/.local/bin/sarment-debug")),
            Some("sarment")
        );
        assert_eq!(
            invoked_tool_name(Path::new("C:\\Users\\dev\\bin\\sarment.exe")),
            Some("sarment")
        );
        assert_eq!(
            invoked_tool_name(Path::new("C:\\Users\\dev\\bin\\saisonnier-dev.exe")),
            Some("saisonnier")
        );
        assert_eq!(invoked_tool_name(Path::new("")), None);
    }

    #[test]
    fn test_resolve_suite_subtool_exe_handles_flavors_siblings_and_cargo_deps() {
        use std::fs;
        use tempfile::tempdir;

        assert_eq!(
            resolve_suite_subtool_exe(
                Some(Path::new("/repo/target/release/vignoble")),
                Some(Path::new("/Users/dev/.local/bin/cep-dev")),
                "saisonnier"
            ),
            PathBuf::from("/repo/target/release/vignoble")
        );
        assert_eq!(
            resolve_suite_subtool_exe(
                Some(Path::new("/usr/local/bin/saisonnier-dev")),
                None,
                "saisonnier"
            ),
            PathBuf::from("/usr/local/bin/saisonnier-dev")
        );
        assert_eq!(
            resolve_suite_subtool_exe(
                None,
                Some(Path::new("/Users/dev/.local/bin/cep-debug")),
                "saisonnier"
            ),
            PathBuf::from("saisonnier-debug")
        );
        assert_eq!(
            resolve_suite_subtool_exe(
                None,
                Some(Path::new("C:\\Users\\dev\\bin\\cep-dev.exe")),
                "saisonnier"
            ),
            PathBuf::from("saisonnier-dev")
        );

        let tmp = tempdir().unwrap();
        let bin_dir = tmp.path().join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let cep_dev = bin_dir.join(format!("cep-dev{}", std::env::consts::EXE_SUFFIX));
        let vignoble_dev = bin_dir.join(format!("vignoble-dev{}", std::env::consts::EXE_SUFFIX));
        let saisonnier_dev =
            bin_dir.join(format!("saisonnier-dev{}", std::env::consts::EXE_SUFFIX));
        fs::write(&cep_dev, b"cep").unwrap();
        fs::write(&vignoble_dev, b"vignoble").unwrap();

        assert_eq!(
            resolve_suite_subtool_exe(Some(&cep_dev), None, "saisonnier"),
            vignoble_dev
        );

        fs::write(&saisonnier_dev, b"saisonnier").unwrap();
        assert_eq!(
            resolve_suite_subtool_exe(Some(&cep_dev), None, "saisonnier"),
            saisonnier_dev
        );

        let deps_dir = tmp.path().join("target").join("debug").join("deps");
        fs::create_dir_all(&deps_dir).unwrap();
        let test_exe = deps_dir.join(format!(
            "saisonnier-0123456789abcdef{}",
            std::env::consts::EXE_SUFFIX
        ));
        let built_vignoble = tmp
            .path()
            .join("target")
            .join("debug")
            .join(format!("vignoble{}", std::env::consts::EXE_SUFFIX));
        fs::write(&test_exe, b"test-bin").unwrap();
        fs::write(&built_vignoble, b"vignoble-bin").unwrap();

        assert_eq!(
            resolve_suite_subtool_exe(Some(&test_exe), None, "saisonnier"),
            built_vignoble
        );

        let cep_test_exe = deps_dir.join(format!(
            "cep-0123456789abcdef{}",
            std::env::consts::EXE_SUFFIX
        ));
        let built_cep = tmp
            .path()
            .join("target")
            .join("debug")
            .join(format!("cep{}", std::env::consts::EXE_SUFFIX));
        let built_saisonnier = tmp
            .path()
            .join("target")
            .join("debug")
            .join(format!("saisonnier{}", std::env::consts::EXE_SUFFIX));
        fs::write(&cep_test_exe, b"cep-test-bin").unwrap();
        fs::write(&built_cep, b"cep-bin").unwrap();
        fs::write(&built_saisonnier, b"saisonnier-bin").unwrap();

        assert_eq!(
            resolve_suite_subtool_exe(Some(&cep_test_exe), None, "saisonnier"),
            built_saisonnier
        );
    }
}
