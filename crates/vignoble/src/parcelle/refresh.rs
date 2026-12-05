use anyhow::Result;
use cli_core::{
    config::PathExpandContext,
    parcelle::{
        set_parcelle_repo_in_toml_file, validate_parcelle_token, validate_ssh_host,
        writable_parcelles_toml_path, ParcelleConfig, RepoKey,
    },
    repo_url::normalize_repo_url,
    ssh::{quote_remote_target_dir, HostConcurrencyLimiter, SshCommandBuilder, SshMode},
};
use git_core::GitRunner;
use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader, Read},
    path::Path,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

pub const DEFAULT_REFRESH_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RefreshSummary {
    pub filled: usize,
    pub already_set: usize,
    pub no_origin: usize,
    pub unreachable: Vec<String>,
}

impl RefreshSummary {
    pub fn is_empty(&self) -> bool {
        self.filled == 0
            && self.already_set == 0
            && self.no_origin == 0
            && self.unreachable.is_empty()
    }

    /// Format a single-line summary of the repository key refresh results.
    pub fn render(&self) -> String {
        let mut parts = Vec::new();
        if self.filled > 0 {
            parts.push(format!("{} filled", self.filled));
        }
        if self.already_set > 0 {
            parts.push(format!("{} already set", self.already_set));
        }
        if self.no_origin > 0 {
            parts.push(format!("{} no origin", self.no_origin));
        }
        if !self.unreachable.is_empty() {
            parts.push(format!(
                "{} unreachable ({}), retry on next postinstall",
                self.unreachable.len(),
                self.unreachable.join(", ")
            ));
        }
        if parts.is_empty() {
            return "repo key: 0 filled".to_string();
        }
        format!("repo key: {}", parts.join(", "))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ProbeOutcome {
    AlreadySet,
    Filled(RepoKey),
    NoOrigin,
    Unreachable,
}

/// Build the remote `/bin/sh` command that checks the Git repository and prints the `origin` URL.
pub fn build_remote_origin_probe_command(remote_path: &str) -> String {
    let quoted = quote_remote_target_dir(remote_path);
    format!(
        "target_dir={quoted}; cd \"$target_dir\" 2>/dev/null && git rev-parse --git-dir >/dev/null 2>&1 && {{ git remote get-url origin 2>/dev/null || true; }}"
    )
}

fn is_executable_file_busy(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::ExecutableFileBusy || err.raw_os_error() == Some(26)
}

fn spawn_with_etxtbsy_retry(cmd: &mut Command) -> std::io::Result<Child> {
    let mut attempts = 0;
    loop {
        match cmd.spawn() {
            Ok(child) => return Ok(child),
            // Retry when a concurrent test thread briefly holds a write descriptor across fork().
            Err(err) if is_executable_file_busy(&err) && attempts < 10 => {
                attempts += 1;
                thread::sleep(Duration::from_millis(5 * attempts));
            }
            Err(err) => return Err(err),
        }
    }
}

fn run_ssh_probe_bounded(
    host: &str,
    remote_cmd: &str,
    timeout: Duration,
    ssh_program: Option<&Path>,
    control_dir: Option<&Path>,
) -> Option<String> {
    let mut builder = SshCommandBuilder::new(host, remote_cmd).mode(SshMode::Background);
    if let Some(prog) = ssh_program {
        builder = builder.ssh_program(prog);
    }
    if let Some(dir) = control_dir {
        builder = builder.control_dir(dir);
    }
    let mut cmd = builder.build_command().ok()?;
    let _permit = HostConcurrencyLimiter::global().acquire(host);

    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let mut child = spawn_with_etxtbsy_retry(&mut cmd).ok()?;
    let start = Instant::now();
    let poll_slice = Duration::from_millis(10);

    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                let elapsed = start.elapsed();
                if elapsed >= timeout {
                    drop(child.stdout.take());
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                let remaining = timeout.saturating_sub(elapsed);
                thread::sleep(remaining.min(poll_slice));
            }
            Err(_) => {
                drop(child.stdout.take());
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };

    if !status.success() {
        return None;
    }

    let stdout = child.stdout.take()?;
    let mut reader = BufReader::new(stdout.take(4096));
    let mut first_line = String::new();
    let _ = reader.read_line(&mut first_line);
    Some(first_line)
}

fn probe_local_parcelle(cfg: &ParcelleConfig, expand_ctx: &PathExpandContext) -> ProbeOutcome {
    let raw_path = cfg.path.trim();
    if raw_path.is_empty() {
        return ProbeOutcome::Unreachable;
    }
    let local_path = expand_ctx.expand_path(raw_path);
    if !local_path.is_dir() {
        return ProbeOutcome::Unreachable;
    }
    let git = GitRunner::new(&local_path, false);
    if git.ensure_git_repository().is_err() {
        return ProbeOutcome::Unreachable;
    }
    match git.git(&["remote", "get-url", "origin"]) {
        Ok(url) => match normalize_repo_url(&url) {
            Some(key) => ProbeOutcome::Filled(key),
            None => ProbeOutcome::NoOrigin,
        },
        Err(_) => ProbeOutcome::NoOrigin,
    }
}

fn probe_remote_parcelle(
    cfg: &ParcelleConfig,
    timeout: Duration,
    ssh_program: Option<&Path>,
    control_dir: Option<&Path>,
) -> ProbeOutcome {
    let Some(host) = cfg.host.as_deref().map(str::trim).filter(|h| !h.is_empty()) else {
        return ProbeOutcome::Unreachable;
    };
    let remote_path = cfg.path.trim();
    if validate_ssh_host(host).is_err()
        || validate_parcelle_token(remote_path, "remote repository path").is_err()
    {
        return ProbeOutcome::Unreachable;
    }
    let remote_cmd = build_remote_origin_probe_command(remote_path);
    let Some(stdout) = run_ssh_probe_bounded(host, &remote_cmd, timeout, ssh_program, control_dir)
    else {
        return ProbeOutcome::Unreachable;
    };
    match normalize_repo_url(stdout.trim()) {
        Some(key) => ProbeOutcome::Filled(key),
        None => ProbeOutcome::NoOrigin,
    }
}

fn collect_probe_outcomes<'a>(
    targets: &'a BTreeMap<String, ParcelleConfig>,
    force: bool,
    timeout: Duration,
    expand_ctx: &PathExpandContext,
    ssh_program: Option<&Path>,
    control_dir: Option<&Path>,
) -> (RefreshSummary, Vec<(&'a str, RepoKey)>) {
    let outcomes: Vec<(&'a str, ProbeOutcome)> = thread::scope(|s| {
        let mut tasks = Vec::with_capacity(targets.len());
        for (name, cfg) in targets {
            let has_repo = cfg
                .repo
                .as_deref()
                .map(str::trim)
                .is_some_and(|r| !r.is_empty());
            if has_repo && !force {
                tasks.push((name.as_str(), None));
            } else {
                let handle = s.spawn(move || {
                    if cfg.is_remote() {
                        probe_remote_parcelle(cfg, timeout, ssh_program, control_dir)
                    } else {
                        probe_local_parcelle(cfg, expand_ctx)
                    }
                });
                tasks.push((name.as_str(), Some(handle)));
            }
        }

        tasks
            .into_iter()
            .map(|(name, handle)| {
                let outcome = match handle {
                    None => ProbeOutcome::AlreadySet,
                    Some(h) => h.join().unwrap_or(ProbeOutcome::Unreachable),
                };
                (name, outcome)
            })
            .collect()
    });

    let mut summary = RefreshSummary::default();
    let mut updates: Vec<(&'a str, RepoKey)> = Vec::new();

    for (name, outcome) in outcomes {
        match outcome {
            ProbeOutcome::AlreadySet => {
                summary.already_set += 1;
            }
            ProbeOutcome::Filled(key) => {
                summary.filled += 1;
                updates.push((name, key));
            }
            ProbeOutcome::NoOrigin => {
                summary.no_origin += 1;
            }
            ProbeOutcome::Unreachable => {
                summary.unreachable.push(name.to_string());
            }
        }
    }

    (summary, updates)
}

/// Probe `origin` for target parcelles and write discovered `repo` keys to `parcelles.toml`.
pub fn try_refresh_repo_keys_with_ssh(
    targets: &BTreeMap<String, ParcelleConfig>,
    force: bool,
    timeout: Duration,
    expand_ctx: &PathExpandContext,
    ssh_program: Option<&Path>,
    control_dir: Option<&Path>,
) -> Result<RefreshSummary> {
    let (summary, updates) = collect_probe_outcomes(
        targets,
        force,
        timeout,
        expand_ctx,
        ssh_program,
        control_dir,
    );
    if !updates.is_empty() {
        let parcelles_path = writable_parcelles_toml_path(expand_ctx);
        set_parcelle_repo_in_toml_file(&parcelles_path, &updates, force)?;
    }
    Ok(summary)
}

/// Probe `origin` for target parcelles and write discovered `repo` keys without propagating errors.
pub fn refresh_repo_keys_with_ssh(
    targets: &BTreeMap<String, ParcelleConfig>,
    force: bool,
    timeout: Duration,
    expand_ctx: &PathExpandContext,
    ssh_program: Option<&Path>,
    control_dir: Option<&Path>,
) -> RefreshSummary {
    let (summary, updates) = collect_probe_outcomes(
        targets,
        force,
        timeout,
        expand_ctx,
        ssh_program,
        control_dir,
    );
    if !updates.is_empty() {
        let parcelles_path = writable_parcelles_toml_path(expand_ctx);
        let _ = set_parcelle_repo_in_toml_file(&parcelles_path, &updates, force);
    }
    summary
}

/// Probe `origin` for target parcelles in parallel and backfill missing `repo` keys.
pub fn refresh_repo_keys(
    targets: &BTreeMap<String, ParcelleConfig>,
    force: bool,
    timeout: Duration,
) -> RefreshSummary {
    let Ok(expand_ctx) = PathExpandContext::from_env() else {
        return RefreshSummary {
            unreachable: targets.keys().cloned().collect(),
            ..RefreshSummary::default()
        };
    };
    refresh_repo_keys_with_ssh(targets, force, timeout, &expand_ctx, None, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cli_core::parcelle::{
        default_parcelles_toml_path, load_parcelles_from_toml_file, load_registered_parcelles,
        upsert_parcelle_in_toml_file,
    };
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn test_refresh_summary_render_formats_buckets_and_unreachable_list() {
        let empty = RefreshSummary::default();
        assert!(empty.is_empty());
        assert_eq!(empty.render(), "repo key: 0 filled");

        let cases: &[(usize, usize, usize, &[&str], &str)] = &[
            (5, 0, 0, &[], "repo key: 5 filled"),
            (0, 3, 0, &[], "repo key: 3 already set"),
            (0, 0, 2, &[], "repo key: 2 no origin"),
            (
                0,
                0,
                0,
                &["devbox/api"],
                "repo key: 1 unreachable (devbox/api), retry on next postinstall",
            ),
            (
                5,
                0,
                0,
                &["devbox/api"],
                "repo key: 5 filled, 1 unreachable (devbox/api), retry on next postinstall",
            ),
            (
                2,
                1,
                1,
                &["devbox/api", "staging/web"],
                "repo key: 2 filled, 1 already set, 1 no origin, 2 unreachable (devbox/api, staging/web), retry on next postinstall",
            ),
        ];

        for &(filled, already_set, no_origin, unreachable, expected) in cases {
            let summary = RefreshSummary {
                filled,
                already_set,
                no_origin,
                unreachable: unreachable.iter().map(|s| s.to_string()).collect(),
            };
            assert!(!summary.is_empty());
            assert_eq!(summary.render(), expected);
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_refresh_repo_keys_bounded_non_fatal_no_fallback_and_force_overwrite() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let ctx = PathExpandContext::for_home(&home);
        let parcelles_path = default_parcelles_toml_path(&ctx);
        let cfg_dir = home.join(".config/vignoble");
        fs::create_dir_all(&cfg_dir).unwrap();

        let init_repo = |dir: &Path, origin: Option<&str>| {
            fs::create_dir_all(dir).unwrap();
            let run = |args: &[&str]| {
                let out = Command::new("git")
                    .args(args)
                    .current_dir(dir)
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .output()
                    .unwrap();
                assert!(out.status.success(), "git {:?} failed", args);
            };
            run(&["init", "-b", "main"]);
            if let Some(url) = origin {
                run(&["remote", "add", "origin", url]);
            }
        };

        let local_web = tmp.path().join("local-web");
        init_repo(&local_web, Some("git@GitHub.com:Owner/local-web.git"));

        let local_no_origin = tmp.path().join("local-no-origin");
        init_repo(&local_no_origin, None);

        let local_path_origin = tmp.path().join("local-path-origin");
        init_repo(&local_path_origin, Some("/srv/git/local-path-origin.git"));

        let local_missing = tmp.path().join("local-missing");

        // Define `devbox/preset-config` with `repo` in `config.toml` only.
        fs::write(
            cfg_dir.join("config.toml"),
            "[parcelle.\"devbox/preset-config\"]\n\
             host = \"user@devbox\"\n\
             path = \"/srv/preset-config\"\n\
             repo = \"github.com/handwritten/preset-config\"\n",
        )
        .unwrap();

        upsert_parcelle_in_toml_file(
            &parcelles_path,
            "local-web",
            &ParcelleConfig::local(local_web.to_string_lossy().into_owned()),
        )
        .unwrap();
        upsert_parcelle_in_toml_file(
            &parcelles_path,
            "local-no-origin",
            &ParcelleConfig::local(local_no_origin.to_string_lossy().into_owned()),
        )
        .unwrap();
        upsert_parcelle_in_toml_file(
            &parcelles_path,
            "local-path-origin",
            &ParcelleConfig::local(local_path_origin.to_string_lossy().into_owned()),
        )
        .unwrap();
        upsert_parcelle_in_toml_file(
            &parcelles_path,
            "local-missing",
            &ParcelleConfig::local(local_missing.to_string_lossy().into_owned()),
        )
        .unwrap();
        upsert_parcelle_in_toml_file(
            &parcelles_path,
            "devbox/api",
            &ParcelleConfig::remote("user@devbox", "/srv/api"),
        )
        .unwrap();
        upsert_parcelle_in_toml_file(
            &parcelles_path,
            "devbox/no-origin",
            &ParcelleConfig::remote("user@devbox", "/srv/no-origin"),
        )
        .unwrap();
        upsert_parcelle_in_toml_file(
            &parcelles_path,
            "devbox/non-git",
            &ParcelleConfig::remote("user@devbox", "/srv/non-git"),
        )
        .unwrap();
        upsert_parcelle_in_toml_file(
            &parcelles_path,
            "devbox/down",
            &ParcelleConfig::remote("user@devbox", "/srv/down"),
        )
        .unwrap();
        upsert_parcelle_in_toml_file(
            &parcelles_path,
            "devbox/slow",
            &ParcelleConfig::remote("user@devbox", "/srv/slow"),
        )
        .unwrap();

        let ssh_log = tmp.path().join("ssh.log");
        let fake_ssh = tmp.path().join("fake-ssh");
        fs::write(
            &fake_ssh,
            format!(
                "#!/bin/sh\n\
                 printf '%s\\n' \"$*\" >> \"{log}\"\n\
                 case \"$*\" in\n\
                   *'/srv/api'*)\n\
                     printf 'https://github.com/owner/api.git\\n'\n\
                     exit 0\n\
                     ;;\n\
                   *'/srv/no-origin'*)\n\
                     exit 0\n\
                     ;;\n\
                   *'/srv/non-git'*)\n\
                     exit 128\n\
                     ;;\n\
                   *'/srv/down'*)\n\
                     echo 'ssh: connect to host devbox port 22: Connection refused' >&2\n\
                     exit 255\n\
                     ;;\n\
                   *'/srv/slow'*)\n\
                     sleep 5\n\
                     exit 0\n\
                     ;;\n\
                   *'/srv/preset-config'*)\n\
                     printf 'git@github.com:probed/preset-config.git\\n'\n\
                     exit 0\n\
                     ;;\n\
                 esac\n\
                 exit 1\n",
                log = ssh_log.display()
            ),
        )
        .unwrap();
        let mut perms = fs::metadata(&fake_ssh).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&fake_ssh, perms).unwrap();

        let mut registered = load_registered_parcelles(&ctx).unwrap();
        // Inject a parcelle with an unsafe host token to verify validation rejects it before SSH.
        registered.insert(
            "bad/host".to_string(),
            ParcelleConfig::remote("-oProxyCommand=evil", "/srv/evil"),
        );

        let start = Instant::now();
        let summary = refresh_repo_keys_with_ssh(
            &registered,
            false,
            Duration::from_millis(150),
            &ctx,
            Some(&fake_ssh),
            Some(tmp.path()),
        );
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_secs(3),
            "expected bounded timeout to kill slow ssh promptly, took {:?}",
            elapsed
        );

        assert_eq!(
            summary,
            RefreshSummary {
                filled: 2,
                already_set: 1,
                no_origin: 3,
                unreachable: vec![
                    "bad/host".to_string(),
                    "devbox/down".to_string(),
                    "devbox/non-git".to_string(),
                    "devbox/slow".to_string(),
                    "local-missing".to_string(),
                ],
            }
        );

        // Verify bounded SSH calls: 5 remote parcelles missing `repo` with valid tokens; 0 for `devbox/preset-config` and `bad/host`.
        let logged = fs::read_to_string(&ssh_log).unwrap();
        let lines: Vec<&str> = logged.lines().collect();
        assert_eq!(
            lines.len(),
            5,
            "expected exactly 5 SSH calls, got:\n{logged}"
        );
        assert!(!logged.contains("/srv/preset-config"));
        assert!(!logged.contains("/srv/evil"));

        // Verify `parcelles.toml` stored only normalized URL keys (no fallback stored, and `config.toml` preset not shadowed).
        let parcelles_only = load_parcelles_from_toml_file(&parcelles_path, &ctx).unwrap();
        assert_eq!(
            parcelles_only.get("local-web").unwrap().repo.as_deref(),
            Some("github.com/Owner/local-web")
        );
        assert_eq!(
            parcelles_only.get("devbox/api").unwrap().repo.as_deref(),
            Some("github.com/owner/api")
        );
        assert_eq!(parcelles_only.get("local-no-origin").unwrap().repo, None);
        assert_eq!(parcelles_only.get("local-path-origin").unwrap().repo, None);
        assert_eq!(parcelles_only.get("devbox/no-origin").unwrap().repo, None);
        assert!(!parcelles_only.contains_key("devbox/preset-config"));

        let merged_after_backfill = load_registered_parcelles(&ctx).unwrap();
        assert_eq!(
            merged_after_backfill
                .get("devbox/preset-config")
                .unwrap()
                .repo
                .as_deref(),
            Some("github.com/handwritten/preset-config")
        );

        // Now run with `force = true` on `devbox/preset-config` and `devbox/api` to verify overwrite in `parcelles.toml`.
        fs::remove_file(&ssh_log).unwrap();
        let mut force_targets = BTreeMap::new();
        force_targets.insert(
            "devbox/preset-config".to_string(),
            merged_after_backfill
                .get("devbox/preset-config")
                .unwrap()
                .clone(),
        );
        force_targets.insert(
            "devbox/api".to_string(),
            merged_after_backfill.get("devbox/api").unwrap().clone(),
        );

        let force_summary = try_refresh_repo_keys_with_ssh(
            &force_targets,
            true,
            Duration::from_secs(2),
            &ctx,
            Some(&fake_ssh),
            Some(tmp.path()),
        )
        .unwrap();
        assert_eq!(
            force_summary,
            RefreshSummary {
                filled: 2,
                already_set: 0,
                no_origin: 0,
                unreachable: Vec::new(),
            }
        );

        let force_logged = fs::read_to_string(&ssh_log).unwrap();
        assert_eq!(force_logged.lines().count(), 2);
        assert!(force_logged.contains("/srv/preset-config"));

        let merged_after_force = load_registered_parcelles(&ctx).unwrap();
        assert_eq!(
            merged_after_force
                .get("devbox/preset-config")
                .unwrap()
                .repo
                .as_deref(),
            Some("github.com/probed/preset-config")
        );
    }
}
