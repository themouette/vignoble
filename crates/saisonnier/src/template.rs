use crate::config::CommandSpec;
use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

#[derive(Debug, Clone)]
pub struct TemplateVars<'a> {
    pub run_id: &'a str,
    pub task_id: &'a str,
    pub status: &'a str,
    pub prompt_file: &'a Path,
    pub log_path: &'a Path,
    pub branch: &'a str,
    pub base: &'a str,
    pub cep: &'a str,
    pub path: &'a Path,
    pub start_sha: &'a str,
    pub end_sha: &'a str,
    pub exit_code: &'a str,
    pub session_path: &'a Path,
    pub session_id: &'a str,
    pub model: &'a str,
    pub labels: &'a str,
}

pub fn slugify_prompt(prompt: &str) -> String {
    let first_line = prompt
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");

    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in first_line.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() {
            slug.push(lower);
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
        if slug.len() >= 40 {
            break;
        }
    }

    let trimmed = slug.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "task".to_string()
    } else {
        trimmed
    }
}

pub fn current_user() -> String {
    let raw = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "user".to_string());
    let sanitized: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = sanitized.trim_matches('-');
    if trimmed.is_empty() {
        "user".to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn render_branch_template(template: &str, run_id: &str, prompt: &str, user: &str) -> String {
    let slug = slugify_prompt(prompt);
    let raw = template
        .replace("{run_id}", run_id)
        .replace("{slug}", &slug)
        .replace("{user}", user);

    sanitize_branch_name(&raw, run_id)
}

fn sanitize_branch_name(raw: &str, fallback_id: &str) -> String {
    let mut parts = Vec::new();
    for segment in raw.split('/') {
        let cleaned: String = segment
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        let trimmed = cleaned.trim_matches(|c| c == '.' || c == '-');
        if !trimmed.is_empty() && !trimmed.contains("..") {
            parts.push(trimmed.to_string());
        }
    }

    if parts.is_empty() {
        format!("saisonnier/{}", fallback_id)
    } else {
        parts.join("/")
    }
}

pub fn render_placeholders(input: &str, vars: &TemplateVars<'_>) -> String {
    input
        .replace("{run_id}", vars.run_id)
        .replace("{task_id}", vars.task_id)
        .replace("{status}", vars.status)
        .replace("{prompt_file}", &vars.prompt_file.to_string_lossy())
        .replace("{log_path}", &vars.log_path.to_string_lossy())
        .replace("{branch}", vars.branch)
        .replace("{base}", vars.base)
        .replace("{cep}", vars.cep)
        .replace("{path}", &vars.path.to_string_lossy())
        .replace("{start_sha}", vars.start_sha)
        .replace("{end_sha}", vars.end_sha)
        .replace("{exit_code}", vars.exit_code)
        .replace("{session_path}", &vars.session_path.to_string_lossy())
        .replace("{session_id}", vars.session_id)
        .replace("{model}", vars.model)
        .replace("{labels}", vars.labels)
}

pub fn build_command(spec: &CommandSpec, vars: &TemplateVars<'_>) -> anyhow::Result<Command> {
    match spec {
        CommandSpec::Shell(_) => {
            let rendered = render_shell_command_string(spec, vars)?;
            let mut cmd = if cfg!(windows) {
                let mut c = Command::new("cmd");
                c.args(["/C", &rendered]);
                c
            } else {
                let mut c = Command::new("sh");
                c.args(["-c", &rendered]);
                c
            };
            cmd.current_dir(vars.path);
            Ok(cmd)
        }
        CommandSpec::Argv(args) => {
            let Some((program, rest)) = args.split_first() else {
                anyhow::bail!("Profile command argv cannot be empty");
            };
            let rendered_program = render_placeholders(program, vars);
            let rendered_rest: Vec<String> = rest
                .iter()
                .map(|arg| render_placeholders(arg, vars))
                .collect();
            let mut cmd = Command::new(rendered_program);
            cmd.args(rendered_rest);
            cmd.current_dir(vars.path);
            Ok(cmd)
        }
    }
}

/// Render a `CommandSpec` into a POSIX shell command string for `tmux` invocation.
pub fn render_shell_command_string(
    spec: &CommandSpec,
    vars: &TemplateVars<'_>,
) -> anyhow::Result<String> {
    match spec {
        CommandSpec::Shell(script) => Ok(render_placeholders(script, vars)),
        CommandSpec::Argv(args) => {
            if args.is_empty() {
                anyhow::bail!("Profile command argv cannot be empty");
            }
            let quoted: Vec<String> = args
                .iter()
                .map(|arg| shell_quote(&render_placeholders(arg, vars)))
                .collect();
            Ok(quoted.join(" "))
        }
    }
}

pub use cli_core::ssh::shell_quote;

pub fn is_valid_env_var_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Render a `CommandSpec` for `tmux` with profile env and `SAISONNIER_*` variables exported before command expansion.
pub fn render_tmux_shell_command(
    spec: &CommandSpec,
    vars: &TemplateVars<'_>,
    profile_env: &BTreeMap<String, String>,
) -> anyhow::Result<String> {
    let rendered = render_shell_command_string(spec, vars)?;
    let mut exports = Vec::new();
    for (key, val) in profile_env {
        if !is_valid_env_var_name(key) {
            anyhow::bail!("Invalid environment variable name '{}' in profile env", key);
        }
        let rendered_val = render_placeholders(val, vars);
        exports.push(format!("{}={}", key, shell_quote(&rendered_val)));
    }
    exports.extend([
        format!("SAISONNIER_RUN_ID={}", shell_quote(vars.run_id)),
        format!(
            "SAISONNIER_PROMPT_FILE={}",
            shell_quote(&vars.prompt_file.to_string_lossy())
        ),
        format!(
            "SAISONNIER_SESSION_PATH={}",
            shell_quote(&vars.session_path.to_string_lossy())
        ),
        format!("SAISONNIER_SESSION_ID={}", shell_quote(vars.session_id)),
        format!("SAISONNIER_CEP={}", shell_quote(vars.cep)),
        format!("SAISONNIER_BRANCH={}", shell_quote(vars.branch)),
        format!("SAISONNIER_BASE={}", shell_quote(vars.base)),
        format!("SAISONNIER_LABELS={}", shell_quote(vars.labels)),
    ]);
    if !vars.model.is_empty() {
        exports.push(format!("SAISONNIER_MODEL={}", shell_quote(vars.model)));
        Ok(format!("export {}; {}", exports.join(" "), rendered))
    } else {
        Ok(format!(
            "export {}; unset SAISONNIER_MODEL; {}",
            exports.join(" "),
            rendered
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_slugify_prompt_handles_multiline_punctuation_and_empty() {
        assert_eq!(
            slugify_prompt("\n  Fix: Auth Token Refresh!  \nMore details here"),
            "fix-auth-token-refresh"
        );
        assert_eq!(slugify_prompt("   !!!   "), "task");
    }

    #[test]
    fn test_render_branch_template_substitutes_all_placeholders() {
        let branch = render_branch_template(
            "{user}/saisonnier/{slug}-{run_id}",
            "20261127-120000-ab12cd",
            "Add dark mode support",
            "julien",
        );
        assert_eq!(
            branch,
            "julien/saisonnier/add-dark-mode-support-20261127-120000-ab12cd"
        );
    }

    #[test]
    fn test_render_placeholders_substitutes_all_fields() {
        let vars = TemplateVars {
            run_id: "r1",
            task_id: "t1",
            status: "completed",
            prompt_file: Path::new("/repo/.git/vignoble/runs/r1.prompt.md"),
            log_path: Path::new("/repo/.git/vignoble/runs/r1.log"),
            branch: "saisonnier/r1",
            base: "origin/main",
            cep: "syrah",
            path: Path::new("/wt/syrah"),
            start_sha: "1111111",
            end_sha: "2222222",
            exit_code: "0",
            session_path: Path::new("/repo/.git/vignoble/runs/r1.session.jsonl"),
            session_id: "00000000-0000-4000-8000-000000000001",
            model: "sonnet:high",
            labels: "env=staging,feature=auth",
        };
        let rendered = render_placeholders(
            "run --id {run_id} --task {task_id} --status {status} --prompt {prompt_file} --log {log_path} --branch {branch} --base {base} --cep {cep} --path {path} --start {start_sha} --end {end_sha} --exit {exit_code} --session {session_path} --sid {session_id} --model {model} --labels {labels}",
            &vars,
        );
        assert_eq!(
            rendered,
            "run --id r1 --task t1 --status completed --prompt /repo/.git/vignoble/runs/r1.prompt.md --log /repo/.git/vignoble/runs/r1.log --branch saisonnier/r1 --base origin/main --cep syrah --path /wt/syrah --start 1111111 --end 2222222 --exit 0 --session /repo/.git/vignoble/runs/r1.session.jsonl --sid 00000000-0000-4000-8000-000000000001 --model sonnet:high --labels env=staging,feature=auth"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_render_tmux_shell_command_expands_env_vars_in_posix_sh() {
        use crate::config::EffectiveConfig;

        let default_cfg = EffectiveConfig::default();
        let pi_resume = default_cfg.profiles["pi"].resume.as_ref().unwrap();
        let claude_resume = default_cfg.profiles["claude"].resume.as_ref().unwrap();
        let empty_env = BTreeMap::new();

        let vars_with_model = TemplateVars {
            run_id: "r1",
            task_id: "t1",
            status: "running",
            prompt_file: Path::new("/repo/.git/vignoble/runs/r1.prompt.md"),
            log_path: Path::new("/repo/.git/vignoble/runs/r1.log"),
            branch: "saisonnier/r1",
            base: "origin/main",
            cep: "syrah",
            path: Path::new("/wt/syrah"),
            start_sha: "1111111",
            end_sha: "",
            exit_code: "",
            session_path: Path::new("/repo/.git/vignoble/runs/r1.session.jsonl"),
            session_id: "00000000-0000-4000-8000-000000000001",
            model: "sonnet:high",
            labels: "env=staging,feature=auth",
        };

        // Replace leading `pi ` / `claude ` binary invocation with `printf '%s\n'` so `/bin/sh -c`
        // prints the expanded argument list after evaluating the exported variables.
        let raw_pi_cmd =
            render_tmux_shell_command(pi_resume, &vars_with_model, &empty_env).unwrap();
        assert!(raw_pi_cmd.contains("SAISONNIER_BASE='origin/main'"));
        assert!(raw_pi_cmd.contains("SAISONNIER_LABELS='env=staging,feature=auth'"));
        let pi_cmd = raw_pi_cmd.replacen("; pi ", "; printf '%s\\n' ", 1);
        let pi_out = Command::new("/bin/sh")
            .env_remove("SAISONNIER_PROMPT")
            .args(["-c", &pi_cmd])
            .output()
            .unwrap();
        assert!(pi_out.status.success());
        let pi_args: Vec<String> = String::from_utf8_lossy(&pi_out.stdout)
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(
            pi_args,
            vec![
                "--model",
                "sonnet:high",
                "--session",
                "/repo/.git/vignoble/runs/r1.session.jsonl"
            ]
        );

        let claude_cmd = render_tmux_shell_command(claude_resume, &vars_with_model, &empty_env)
            .unwrap()
            .replacen("; claude ", "; printf '%s\\n' ", 1);
        let claude_out = Command::new("/bin/sh")
            .env_remove("SAISONNIER_PROMPT")
            .args(["-c", &claude_cmd])
            .output()
            .unwrap();
        assert!(claude_out.status.success());
        let claude_args: Vec<String> = String::from_utf8_lossy(&claude_out.stdout)
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(
            claude_args,
            vec![
                "--model",
                "sonnet:high",
                "--resume",
                "00000000-0000-4000-8000-000000000001"
            ]
        );

        // When no model is resolved, stale `SAISONNIER_MODEL` in the parent environment is unset.
        let vars_without_model = TemplateVars {
            model: "",
            ..vars_with_model
        };
        let pi_no_model_cmd = render_tmux_shell_command(pi_resume, &vars_without_model, &empty_env)
            .unwrap()
            .replacen("; pi ", "; printf '%s\\n' ", 1);
        let pi_no_model_out = Command::new("/bin/sh")
            .env("SAISONNIER_MODEL", "stale-tmux-model")
            .env_remove("SAISONNIER_PROMPT")
            .args(["-c", &pi_no_model_cmd])
            .output()
            .unwrap();
        assert!(pi_no_model_out.status.success());
        let pi_no_model_args: Vec<String> = String::from_utf8_lossy(&pi_no_model_out.stdout)
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(
            pi_no_model_args,
            vec!["--session", "/repo/.git/vignoble/runs/r1.session.jsonl"]
        );

        let pi_interactive = default_cfg.profiles["pi"].interactive.as_ref().unwrap();
        let claude_interactive = default_cfg.profiles["claude"].interactive.as_ref().unwrap();

        let pi_inter_script = render_shell_command_string(pi_interactive, &vars_with_model)
            .unwrap()
            .replacen("pi ", "printf '%s\\n' ", 1);
        let pi_inter_with_prompt = Command::new("/bin/sh")
            .env("SAISONNIER_MODEL", "sonnet:high")
            .env(
                "SAISONNIER_SESSION_PATH",
                "/repo/.git/vignoble/runs/r1.session.jsonl",
            )
            .env("SAISONNIER_PROMPT", "Fix token refresh")
            .args(["-c", &pi_inter_script])
            .output()
            .unwrap();
        let pi_inter_args: Vec<String> = String::from_utf8_lossy(&pi_inter_with_prompt.stdout)
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(
            pi_inter_args,
            vec![
                "--model",
                "sonnet:high",
                "--session",
                "/repo/.git/vignoble/runs/r1.session.jsonl",
                "Fix token refresh"
            ]
        );

        let pi_inter_no_prompt = Command::new("/bin/sh")
            .env_remove("SAISONNIER_MODEL")
            .env(
                "SAISONNIER_SESSION_PATH",
                "/repo/.git/vignoble/runs/r1.session.jsonl",
            )
            .env("SAISONNIER_PROMPT", "")
            .args(["-c", &pi_inter_script])
            .output()
            .unwrap();
        let pi_inter_empty_args: Vec<String> = String::from_utf8_lossy(&pi_inter_no_prompt.stdout)
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(
            pi_inter_empty_args,
            vec!["--session", "/repo/.git/vignoble/runs/r1.session.jsonl"]
        );

        let claude_inter_script = render_shell_command_string(claude_interactive, &vars_with_model)
            .unwrap()
            .replace("claude ", "printf '%s\\n' ");
        let claude_inter_with_prompt = Command::new("/bin/sh")
            .env_remove("SAISONNIER_CONTINUE_FROM")
            .env("SAISONNIER_MODEL", "opus")
            .env(
                "SAISONNIER_SESSION_ID",
                "00000000-0000-4000-8000-000000000001",
            )
            .env("SAISONNIER_PROMPT", "Review PR")
            .args(["-c", &claude_inter_script])
            .output()
            .unwrap();
        let claude_inter_args: Vec<String> =
            String::from_utf8_lossy(&claude_inter_with_prompt.stdout)
                .lines()
                .map(str::to_string)
                .collect();
        assert_eq!(
            claude_inter_args,
            vec![
                "--model",
                "opus",
                "--session-id",
                "00000000-0000-4000-8000-000000000001",
                "Review PR"
            ]
        );

        let claude_inter_continued = Command::new("/bin/sh")
            .env("SAISONNIER_CONTINUE_FROM", "parent-run-1")
            .env("SAISONNIER_MODEL", "opus")
            .env(
                "SAISONNIER_SESSION_ID",
                "00000000-0000-4000-8000-000000000001",
            )
            .env("SAISONNIER_PROMPT", "Review PR")
            .args(["-c", &claude_inter_script])
            .output()
            .unwrap();
        let claude_inter_continued_args: Vec<String> =
            String::from_utf8_lossy(&claude_inter_continued.stdout)
                .lines()
                .map(str::to_string)
                .collect();
        assert_eq!(
            claude_inter_continued_args,
            vec![
                "--model",
                "opus",
                "--resume",
                "00000000-0000-4000-8000-000000000001",
                "Review PR"
            ]
        );
    }

    #[test]
    fn test_render_tmux_shell_command_exports_profile_env_and_validates_names() {
        let vars = TemplateVars {
            run_id: "r1",
            task_id: "t1",
            status: "running",
            prompt_file: Path::new("/repo/.git/vignoble/runs/r1.prompt.md"),
            log_path: Path::new("/repo/.git/vignoble/runs/r1.log"),
            branch: "saisonnier/r1",
            base: "origin/main",
            cep: "syrah",
            path: Path::new("/wt/syrah"),
            start_sha: "1111111",
            end_sha: "",
            exit_code: "",
            session_path: Path::new("/repo/.git/vignoble/runs/r1.session.jsonl"),
            session_id: "00000000-0000-4000-8000-000000000001",
            model: "opus",
            labels: "feature=auth",
        };
        let mut profile_env = BTreeMap::new();
        profile_env.insert(
            "PI_AUTOMODE_SETTINGS_JSON".to_string(),
            r#"{"cep":"{cep}","base":"{base}","quote":"it's"}"#.to_string(),
        );
        let spec = CommandSpec::Shell(
            r#"pi ${SAISONNIER_MODEL:+--model "$SAISONNIER_MODEL"} --session "$SAISONNIER_SESSION_PATH""#
                .to_string(),
        );

        let cmd = render_tmux_shell_command(&spec, &vars, &profile_env).unwrap();
        assert!(cmd.starts_with(
            "export PI_AUTOMODE_SETTINGS_JSON='{\"cep\":\"syrah\",\"base\":\"origin/main\",\"quote\":\"it'\\''s\"}' SAISONNIER_RUN_ID='r1'"
        ));
        assert!(cmd.contains(
            "SAISONNIER_BRANCH='saisonnier/r1' SAISONNIER_BASE='origin/main' SAISONNIER_LABELS='feature=auth' SAISONNIER_MODEL='opus'; pi "
        ));

        let mut invalid_env = BTreeMap::new();
        invalid_env.insert("BAD-NAME".to_string(), "1".to_string());
        assert!(render_tmux_shell_command(&spec, &vars, &invalid_env).is_err());
    }

    #[test]
    fn test_builtin_profiles_command_template_variable_parity() {
        use crate::config::{CompleteBuiltInConfig, BUILTIN_PROFILE_SLUGS, DEFAULTS_TOML};

        let strict = CompleteBuiltInConfig::parse_and_validate(DEFAULTS_TOML).unwrap();
        let slugs: Vec<&str> = strict
            .saisonnier
            .profiles
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(slugs, BUILTIN_PROFILE_SLUGS);

        let vars = TemplateVars {
            run_id: "r1",
            task_id: "t1",
            status: "running",
            prompt_file: Path::new("/repo/.git/vignoble/runs/r1.prompt.md"),
            log_path: Path::new("/repo/.git/vignoble/runs/r1.log"),
            branch: "saisonnier/r1",
            base: "origin/main",
            cep: "syrah",
            path: Path::new("/wt/syrah"),
            start_sha: "1111111",
            end_sha: "",
            exit_code: "",
            session_path: Path::new("/repo/.git/vignoble/runs/r1.session.jsonl"),
            session_id: "00000000-0000-4000-8000-000000000001",
            model: "custom-model",
            labels: "env=test",
        };

        for (slug, profile) in &strict.saisonnier.profiles {
            let run_str = render_shell_command_string(&profile.run, &vars).unwrap();
            assert!(
                run_str.contains("SAISONNIER_MODEL"),
                "Built-in profile '{}' run command must reference SAISONNIER_MODEL: {}",
                slug,
                run_str
            );
            assert!(
                run_str.contains("SAISONNIER_PROMPT"),
                "Built-in profile '{}' run command must reference SAISONNIER_PROMPT: {}",
                slug,
                run_str
            );
            assert!(
                run_str.contains("SAISONNIER_SESSION_PATH")
                    || run_str.contains("SAISONNIER_SESSION_ID"),
                "Built-in profile '{}' run command must reference SAISONNIER_SESSION_PATH or SAISONNIER_SESSION_ID: {}",
                slug,
                run_str
            );

            let interactive_str = render_shell_command_string(&profile.interactive, &vars).unwrap();
            assert!(
                interactive_str.contains("SAISONNIER_MODEL"),
                "Built-in profile '{}' interactive command must reference SAISONNIER_MODEL: {}",
                slug,
                interactive_str
            );
            assert!(
                interactive_str.contains("SAISONNIER_PROMPT"),
                "Built-in profile '{}' interactive command must reference SAISONNIER_PROMPT: {}",
                slug,
                interactive_str
            );

            let resume_str = render_shell_command_string(&profile.resume, &vars).unwrap();
            assert!(
                resume_str.contains("SAISONNIER_MODEL"),
                "Built-in profile '{}' resume command must reference SAISONNIER_MODEL: {}",
                slug,
                resume_str
            );
            assert!(
                resume_str.contains("SAISONNIER_SESSION_PATH")
                    || resume_str.contains("SAISONNIER_SESSION_ID"),
                "Built-in profile '{}' resume command must reference SAISONNIER_SESSION_PATH or SAISONNIER_SESSION_ID: {}",
                slug,
                resume_str
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_builtin_profiles_posix_sh_parity_for_run_interactive_and_resume() {
        use crate::config::{EffectiveConfig, BUILTIN_PROFILE_SLUGS};
        use std::fs;
        use std::os::unix::fs::PermissionsExt;

        let cfg = EffectiveConfig::default();
        let slugs: Vec<&str> = cfg.profiles.keys().map(String::as_str).collect();
        assert_eq!(slugs, BUILTIN_PROFILE_SLUGS);

        let tmp = tempfile::tempdir().unwrap();
        let bin_dir = tmp.path().join("bin");
        fs::create_dir_all(&bin_dir).unwrap();

        // Install a mock agent executable for every built-in profile slug that records argv
        // to $CAPTURE_ARGS_FILE and emits a JSONL line to stdout (for `> $SAISONNIER_SESSION_PATH`).
        for slug in BUILTIN_PROFILE_SLUGS {
            let script_path = bin_dir.join(slug);
            let script = format!(
                "#!/bin/sh\nprintf '%s\\n' \"$0\" \"$@\" > \"$CAPTURE_ARGS_FILE\"\nprintf '{{\"agent\":\"{}\"}}\\n'\n",
                slug
            );
            fs::write(&script_path, script).unwrap();
            let mut perms = fs::metadata(&script_path).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&script_path, perms).unwrap();
        }

        let orig_path = std::env::var("PATH").unwrap_or_default();
        let test_path = format!("{}:{}", bin_dir.display(), orig_path);

        for (slug, profile) in &cfg.profiles {
            let session_path = tmp.path().join(format!("{}.session.jsonl", slug));
            let prompt_file = tmp.path().join(format!("{}.prompt.md", slug));
            let capture_file = tmp.path().join(format!("{}.args.txt", slug));
            let session_id = format!("sid-{}-0001", slug);

            let log_path = tmp.path().join(format!("{}.log", slug));
            let vars_with_model = TemplateVars {
                run_id: "run-parity-1",
                task_id: "task-parity-1",
                status: "running",
                prompt_file: &prompt_file,
                log_path: &log_path,
                branch: "saisonnier/parity",
                base: "origin/main",
                cep: "syrah",
                path: tmp.path(),
                start_sha: "1111111",
                end_sha: "",
                exit_code: "",
                session_path: &session_path,
                session_id: &session_id,
                model: "parity-model-v1",
                labels: "suite:parity",
            };
            let vars_without_model = TemplateVars {
                model: "",
                ..vars_with_model
            };

            let read_captured_args = |path: &Path| -> Vec<String> {
                let raw = fs::read_to_string(path).unwrap_or_default();
                let mut lines: Vec<String> = raw.lines().map(str::to_string).collect();
                if !lines.is_empty() {
                    lines.remove(0); // Drop $0
                }
                lines
            };

            // 1. `run` with SAISONNIER_MODEL and SAISONNIER_PROMPT
            let _ = fs::remove_file(&session_path);
            let _ = fs::remove_file(&capture_file);
            let run_cmd = render_tmux_shell_command(
                profile.run.as_ref().unwrap(),
                &vars_with_model,
                &profile.env,
            )
            .unwrap();
            let out = Command::new("/bin/sh")
                .env("PATH", &test_path)
                .env("CAPTURE_ARGS_FILE", &capture_file)
                .env("SAISONNIER_PROMPT", "Implement feature parity")
                .args(["-c", &run_cmd])
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{} run with model failed: {}",
                slug,
                String::from_utf8_lossy(&out.stderr)
            );
            let args = read_captured_args(&capture_file);
            assert!(
                args.windows(2).any(|w| w == ["--model", "parity-model-v1"]),
                "{} run with model did not pass `--model parity-model-v1`: {:?}",
                slug,
                args
            );
            assert!(
                args.iter().any(|a| a == "Implement feature parity"),
                "{} run did not pass SAISONNIER_PROMPT: {:?}",
                slug,
                args
            );
            let passes_session_in_argv = args
                .iter()
                .any(|a| a == &session_path.to_string_lossy() || a == &session_id);
            let redirects_to_session_path = session_path.is_file()
                && fs::read_to_string(&session_path)
                    .unwrap_or_default()
                    .contains(slug);
            assert!(
                passes_session_in_argv || redirects_to_session_path,
                "{} run must pass session arg or redirect stdout to SAISONNIER_SESSION_PATH (args={:?})",
                slug,
                args
            );

            // 1b. `run` with SAISONNIER_CONTINUE_FROM passes session continuation arg and appends to SAISONNIER_SESSION_PATH
            fs::write(&session_path, "{\"parent\":true}\n").unwrap();
            let _ = fs::remove_file(&capture_file);
            let out_cont = Command::new("/bin/sh")
                .env("PATH", &test_path)
                .env("CAPTURE_ARGS_FILE", &capture_file)
                .env("SAISONNIER_CONTINUE_FROM", "parent-run-1")
                .env("SAISONNIER_PROMPT", "Continue feature parity")
                .args(["-c", &run_cmd])
                .output()
                .unwrap();
            assert!(
                out_cont.status.success(),
                "{} run with SAISONNIER_CONTINUE_FROM failed: {}",
                slug,
                String::from_utf8_lossy(&out_cont.stderr)
            );
            let cont_args = read_captured_args(&capture_file);
            assert!(
                cont_args
                    .iter()
                    .any(|a| a == &session_path.to_string_lossy() || a == &session_id),
                "{} continued run must pass session_path or session_id in argv: {:?}",
                slug,
                cont_args
            );
            let cont_session_raw = fs::read_to_string(&session_path).unwrap_or_default();
            assert!(
                cont_session_raw.contains("{\"parent\":true}"),
                "{} continued run truncated existing session_path instead of preserving/appending: {}",
                slug,
                cont_session_raw
            );

            // 2. `run` without model unsets stale SAISONNIER_MODEL
            let _ = fs::remove_file(&capture_file);
            let run_no_model_cmd = render_tmux_shell_command(
                profile.run.as_ref().unwrap(),
                &vars_without_model,
                &profile.env,
            )
            .unwrap();
            let out = Command::new("/bin/sh")
                .env("PATH", &test_path)
                .env("CAPTURE_ARGS_FILE", &capture_file)
                .env("SAISONNIER_MODEL", "stale-parent-model")
                .env("SAISONNIER_PROMPT", "Implement feature parity")
                .args(["-c", &run_no_model_cmd])
                .output()
                .unwrap();
            assert!(out.status.success(), "{} run without model failed", slug);
            let args = read_captured_args(&capture_file);
            assert!(
                !args
                    .iter()
                    .any(|a| a == "--model" || a == "stale-parent-model"),
                "{} run without model leaked model flag: {:?}",
                slug,
                args
            );
            assert!(
                !args.iter().any(|a| a.is_empty()),
                "{} run without model injected empty arg: {:?}",
                slug,
                args
            );

            // 3. `interactive` with model and prompt
            let _ = fs::remove_file(&capture_file);
            let inter_cmd = render_tmux_shell_command(
                profile.interactive.as_ref().unwrap(),
                &vars_with_model,
                &profile.env,
            )
            .unwrap();
            let out = Command::new("/bin/sh")
                .env("PATH", &test_path)
                .env("CAPTURE_ARGS_FILE", &capture_file)
                .env("SAISONNIER_PROMPT", "Interactive prompt text")
                .args(["-c", &inter_cmd])
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{} interactive with model+prompt failed",
                slug
            );
            let args = read_captured_args(&capture_file);
            assert!(
                args.windows(2).any(|w| w == ["--model", "parity-model-v1"]),
                "{} interactive did not pass `--model parity-model-v1`: {:?}",
                slug,
                args
            );
            assert!(
                args.iter().any(|a| a == "Interactive prompt text"),
                "{} interactive did not pass SAISONNIER_PROMPT: {:?}",
                slug,
                args
            );

            // 4. `interactive` without model and with empty SAISONNIER_PROMPT
            let _ = fs::remove_file(&capture_file);
            let inter_empty_cmd = render_tmux_shell_command(
                profile.interactive.as_ref().unwrap(),
                &vars_without_model,
                &profile.env,
            )
            .unwrap();
            let out = Command::new("/bin/sh")
                .env("PATH", &test_path)
                .env("CAPTURE_ARGS_FILE", &capture_file)
                .env("SAISONNIER_MODEL", "stale-parent-model")
                .env("SAISONNIER_PROMPT", "")
                .args(["-c", &inter_empty_cmd])
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{} interactive without model/prompt failed",
                slug
            );
            let args = read_captured_args(&capture_file);
            assert!(
                !args
                    .iter()
                    .any(|a| a == "--model" || a == "stale-parent-model"),
                "{} interactive without model leaked model flag: {:?}",
                slug,
                args
            );
            assert!(
                !args.iter().any(|a| a.is_empty()),
                "{} interactive with empty prompt injected empty arg: {:?}",
                slug,
                args
            );

            // 5. `resume` with model
            let _ = fs::remove_file(&capture_file);
            let resume_cmd = render_tmux_shell_command(
                profile.resume.as_ref().unwrap(),
                &vars_with_model,
                &profile.env,
            )
            .unwrap();
            let out = Command::new("/bin/sh")
                .env("PATH", &test_path)
                .env("CAPTURE_ARGS_FILE", &capture_file)
                .args(["-c", &resume_cmd])
                .output()
                .unwrap();
            assert!(out.status.success(), "{} resume with model failed", slug);
            let args = read_captured_args(&capture_file);
            assert!(
                args.windows(2).any(|w| w == ["--model", "parity-model-v1"]),
                "{} resume did not pass `--model parity-model-v1`: {:?}",
                slug,
                args
            );
            assert!(
                args.iter()
                    .any(|a| a == &session_path.to_string_lossy() || a == &session_id),
                "{} resume did not pass session path or session id: {:?}",
                slug,
                args
            );

            // 6. `resume` without model unsets stale SAISONNIER_MODEL
            let _ = fs::remove_file(&capture_file);
            let resume_no_model_cmd = render_tmux_shell_command(
                profile.resume.as_ref().unwrap(),
                &vars_without_model,
                &profile.env,
            )
            .unwrap();
            let out = Command::new("/bin/sh")
                .env("PATH", &test_path)
                .env("CAPTURE_ARGS_FILE", &capture_file)
                .env("SAISONNIER_MODEL", "stale-parent-model")
                .args(["-c", &resume_no_model_cmd])
                .output()
                .unwrap();
            assert!(out.status.success(), "{} resume without model failed", slug);
            let args = read_captured_args(&capture_file);
            assert!(
                !args
                    .iter()
                    .any(|a| a == "--model" || a == "stale-parent-model"),
                "{} resume without model leaked model flag: {:?}",
                slug,
                args
            );
            assert!(
                args.iter()
                    .any(|a| a == &session_path.to_string_lossy() || a == &session_id),
                "{} resume without model did not pass session path or session id: {:?}",
                slug,
                args
            );
        }
    }
}
