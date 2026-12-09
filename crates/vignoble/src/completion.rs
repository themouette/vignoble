use crate::{Cli, Shell};
use clap::CommandFactory;
use clap_complete::generate;

#[derive(Debug, Default)]
struct SaisonnierCompletionMetadata {
    filter_flag_subcmds: Vec<String>,
    label_flag_subcmds: Vec<String>,
    positional_spec_subcmds: Vec<String>,
    fish_option_subcmd_flags: Vec<(String, Vec<String>, Vec<char>)>,
    fish_positional_subcmds: Vec<String>,
}

fn collect_saisonnier_completion_metadata(cmd: &clap::Command) -> SaisonnierCompletionMetadata {
    let mut meta = SaisonnierCompletionMetadata::default();

    for sub in cmd.get_subcommands() {
        if sub.is_hide_set() {
            continue;
        }
        let canonical = sub.get_name().to_string();
        let mut all_names = vec![canonical.clone()];
        for alias in sub.get_all_aliases() {
            if !all_names.iter().any(|existing| existing == alias) {
                all_names.push(alias.to_string());
            }
        }

        let mut has_filter_flag = false;
        let mut has_label_flag = false;
        let mut has_positional_spec = false;
        let mut long_flags = Vec::new();
        let mut short_flags = Vec::new();

        for arg in sub.get_arguments() {
            let value_names: Vec<&str> = arg
                .get_value_names()
                .map(|names| names.iter().map(|s| s.as_str()).collect())
                .unwrap_or_default();
            let is_label_or_filter = value_names.iter().any(|&vn| vn == "FILTER" || vn == "SPEC");
            if is_label_or_filter {
                if let Some(shorts) = arg.get_short_and_visible_aliases() {
                    for ch in shorts {
                        if ch == 'f' {
                            has_filter_flag = true;
                        }
                        if ch == 'l' {
                            has_label_flag = true;
                        }
                        if !short_flags.contains(&ch) {
                            short_flags.push(ch);
                        }
                    }
                }
                if let Some(longs) = arg.get_long_and_visible_aliases() {
                    for l in longs {
                        if l == "filter" {
                            has_filter_flag = true;
                        }
                        if l == "label" {
                            has_label_flag = true;
                        }
                        if !long_flags.iter().any(|existing| existing == l) {
                            long_flags.push(l.to_string());
                        }
                    }
                }
            }
            if value_names.contains(&"TARGET|SPEC") {
                has_positional_spec = true;
            }
        }

        if has_filter_flag {
            meta.filter_flag_subcmds.push(canonical.clone());
        }
        if has_label_flag {
            meta.label_flag_subcmds.push(canonical.clone());
        }
        if has_positional_spec {
            meta.positional_spec_subcmds.push(canonical.clone());
            for name in &all_names {
                meta.fish_positional_subcmds.push(name.clone());
            }
        }
        if !long_flags.is_empty() || !short_flags.is_empty() {
            for name in all_names {
                meta.fish_option_subcmd_flags
                    .push((name, long_flags.clone(), short_flags.clone()));
            }
        }
    }

    meta.filter_flag_subcmds.sort();
    meta.label_flag_subcmds.sort();
    meta.positional_spec_subcmds.sort();
    meta
}

pub fn enhance_saisonnier_completion(
    shell: Shell,
    cmd: &clap::Command,
    raw_script: &str,
) -> String {
    let meta = collect_saisonnier_completion_metadata(cmd);
    match shell {
        Shell::Bash => {
            let filter_pattern = meta.filter_flag_subcmds.join("|");
            let label_pattern = meta.label_flag_subcmds.join("|");
            let positional_pattern = meta.positional_spec_subcmds.join("|");
            let helper = format!(
                r#"_saisonnier_complete_labels() {{
    _vignoble_dynamic_complete "${{1:-saisonnier}}" complete-labels "$2" "$3" 1 "${{COMP_WORDS[@]}}"
}}

_saisonnier_try_complete_labels() {{
    local bin="${{1:-${{COMP_WORDS[0]:-saisonnier}}}}" cmd="$2"
    if _vignoble_try_complete_parcelles "$bin" "$cmd"; then
        return 0
    fi
    local subcmd="${{cmd#saisonnier__subcmd__}}"
    if [[ "$subcmd" == "$cmd" && "$cmd" != "saisonnier" ]]; then
        return 1
    fi

    local raw_cur="" raw_prev=""
    _vignoble_extract_cur_prev

    case "$subcmd" in
        saisonnier|{filter_pattern})
            case "$raw_prev" in
                -f|--filter)
                    _saisonnier_complete_labels "$bin" "$raw_cur" ""
                    return 0
                    ;;
            esac
            case "$raw_cur" in
                --filter=*)
                    _saisonnier_complete_labels "$bin" "$raw_cur" "--filter="
                    return 0
                    ;;
                -f=*)
                    _saisonnier_complete_labels "$bin" "$raw_cur" "-f="
                    return 0
                    ;;
            esac
            ;;
    esac

    case "$subcmd" in
        {label_pattern})
            case "$raw_prev" in
                -l|--label)
                    _saisonnier_complete_labels "$bin" "$raw_cur" ""
                    return 0
                    ;;
            esac
            case "$raw_cur" in
                --label=*)
                    _saisonnier_complete_labels "$bin" "$raw_cur" "--label="
                    return 0
                    ;;
                -l=*)
                    _saisonnier_complete_labels "$bin" "$raw_cur" "-l="
                    return 0
                    ;;
            esac
            ;;
    esac

    case "$subcmd" in
        {positional_pattern})
            case "$raw_prev" in
                -P|--parcelle)
                    return 1
                    ;;
            esac
            case "$raw_cur" in
                --*|-P=*|-f|-l|-P|-d|-h)
                    return 1
                    ;;
            esac
            _saisonnier_complete_labels "$bin" "$raw_cur" ""
            if [[ ${{#COMPREPLY[@]}} -gt 0 || "$raw_cur" == *[:=]* || "$raw_cur" == +* ]]; then
                return 0
            fi
            return 1
            ;;
    esac

    return 1
}}
"#
            );

            let updated = raw_script
                .replacen(
                    "            \",$1\")\n",
                    "            \",$1\"|\",saisonnier\"|\",saisonnier-dev\"|\",saisonnier-debug\")\n",
                    1,
                )
                .replacen(
                    "\n    case \"${cmd}\" in\n",
                    "\n    if _saisonnier_try_complete_labels \"$1\" \"$cmd\" \"$cur\"; then\n        return 0\n    fi\n\n    case \"${cmd}\" in\n",
                    1,
                );
            format!("{helper}\n{updated}")
        }
        Shell::Zsh => {
            let helper = r#"_saisonnier_complete_labels() {
    local -a key_cands val_cands
    local cand
    while IFS= read -r cand; do
        [[ -z "$cand" ]] && continue
        if [[ "$cand" == *: ]]; then
            key_cands+=("$cand")
        else
            val_cands+=("$cand")
        fi
    done < <(command "${service:-saisonnier}" complete-labels -- "${PREFIX}" "${_saisonnier_orig_words[@]:-${words[@]}}" 2>/dev/null)
    (( ${#key_cands} )) && compadd -V saisonnier_label_keys -Q -S '' -- "${key_cands[@]}"
    (( ${#val_cands} )) && compadd -V saisonnier_label_vals -Q -- "${val_cands[@]}"
}
"#;
            let mut out = String::with_capacity(raw_script.len() + helper.len() + 256);
            out.push_str(helper);
            out.push('\n');
            let mut patched_top_args = false;
            for line in raw_script.lines() {
                if line == "    typeset -A opt_args" {
                    out.push_str(line);
                    out.push('\n');
                    out.push_str("    local -a _saisonnier_orig_words=(\"${words[@]}\")\n");
                } else if !patched_top_args
                    && line == "    _arguments \"${_arguments_options[@]}\" : \\"
                {
                    patched_top_args = true;
                    out.push_str("    _arguments \"${_arguments_options[@]}\" -A \"-*\" : \\\n");
                } else if line.starts_with("'*::specs -- ") && line.ends_with(":_default' \\") {
                    let rewritten = line.replacen("'*::specs -- ", "'*:specs -- ", 1).replacen(
                        ":_default' \\",
                        ":_saisonnier_complete_labels' \\",
                        1,
                    );
                    out.push_str(&rewritten);
                    out.push('\n');
                } else {
                    let rewritten = line
                        .replace(":FILTER:_default", ":FILTER:_saisonnier_complete_labels")
                        .replace(":SPEC:_default", ":SPEC:_saisonnier_complete_labels")
                        .replace(":TURN:_default", ":TURN:")
                        .replace(":SECS:_default", ":SECS:")
                        .replace(":LIMIT:_default", ":LIMIT:");
                    out.push_str(&rewritten);
                    out.push('\n');
                }
            }
            out
        }
        Shell::Fish => {
            let helper = r#"function __fish_saisonnier_complete_labels
    set -l cur (string replace -r '^(-[fl]|--(label|filter))=' '' -- (commandline -ct))
    set -l tokens (commandline -opc)
    set -l bin (__fish_vignoble_invoked_bin saisonnier)
    command "$bin" complete-labels -- "$cur" $tokens 2>/dev/null
end
"#;
            let mut out = String::with_capacity(raw_script.len() + helper.len() + 512);
            out.push_str(helper);
            out.push('\n');
            for line in raw_script.lines() {
                let mut matched = false;
                if line.starts_with("complete -c saisonnier ") && line.ends_with(" -r") {
                    if line.contains("-n \"__fish_saisonnier_needs_command\" ")
                        && (line.contains(" -l filter ") || line.contains(" -s f "))
                    {
                        matched = true;
                    } else {
                        for (sub_name, longs, shorts) in &meta.fish_option_subcmd_flags {
                            let sub_cond =
                                format!("-n \"__fish_saisonnier_using_subcommand {sub_name}\" ");
                            if !line.contains(&sub_cond) {
                                continue;
                            }
                            let has_flag =
                                longs.iter().any(|l| line.contains(&format!(" -l {l} ")))
                                    || shorts.iter().any(|s| line.contains(&format!(" -s {s} ")));
                            if has_flag {
                                matched = true;
                                break;
                            }
                        }
                    }
                }
                out.push_str(line);
                if matched {
                    out.push_str(" -f -a \"(__fish_saisonnier_complete_labels)\"");
                } else if line.ends_with(" -r")
                    && ((line.contains("-n \"__fish_saisonnier_using_subcommand logs\" ")
                        && line.contains(" -s t -l turn "))
                        || line.contains(" -l watch-interval ")
                        || line.contains(" -s n -l limit "))
                {
                    out.push_str(" -f");
                }
                out.push('\n');
            }
            for sub_name in &meta.fish_positional_subcmds {
                out.push_str(&format!(
                    "complete -c saisonnier -n \"__fish_saisonnier_using_subcommand {sub_name}\" -f -a \"(__fish_saisonnier_complete_labels)\"\n"
                ));
            }
            out
        }
    }
}

fn enhance_parcelle_completion(shell: Shell, script: &str) -> String {
    match shell {
        Shell::Bash => {
            let helper = r#"_vignoble_extract_cur_prev() {
    local line_prefix="${COMP_LINE:0:${COMP_POINT:-${#COMP_LINE}}}"
    raw_cur=""
    raw_prev=""
    if [[ -n "${COMP_LINE:-}" ]]; then
        if [[ "$line_prefix" =~ [[:space:]]$ ]]; then
            if [[ "$line_prefix" =~ ([^[:space:]]+)[[:space:]]+$ ]]; then
                raw_prev="${BASH_REMATCH[1]}"
            fi
        else
            if [[ "$line_prefix" =~ ([^[:space:]]+)$ ]]; then
                raw_cur="${BASH_REMATCH[1]}"
            fi
            if [[ "$line_prefix" =~ ([^[:space:]]+)[[:space:]]+[^[:space:]]+$ ]]; then
                raw_prev="${BASH_REMATCH[1]}"
            fi
        fi
    else
        raw_cur="${COMP_WORDS[COMP_CWORD]:-}"
        if [[ ${COMP_CWORD:-0} -ge 1 ]]; then
            raw_prev="${COMP_WORDS[COMP_CWORD-1]:-}"
        fi
    fi
}

_vignoble_dynamic_complete() {
    local bin="$1" subcmd="$2" raw_cur="$3" opt_prefix="$4" nospace_on_colon="$5"
    shift 5
    local input="${raw_cur#"$opt_prefix"}"
    local strip_prefix=""
    if [[ "$raw_cur" == *[:=]* ]]; then
        local raw_tail="${raw_cur##*[:=]}"
        strip_prefix="${raw_cur:0:${#raw_cur}-${#raw_tail}}"
    fi
    COMPREPLY=()
    local has_colon_suffix=0
    local cand full_cand stripped
    while IFS= read -r cand; do
        [[ -z "$cand" ]] && continue
        [[ "$cand" == *: ]] && has_colon_suffix=1
        full_cand="${opt_prefix}${cand}"
        stripped="${full_cand#"$strip_prefix"}"
        COMPREPLY+=("$stripped")
    done < <(command "$bin" "$subcmd" -- "$input" "$@" 2>/dev/null)
    if [[ "$nospace_on_colon" -eq 1 && $has_colon_suffix -eq 1 ]]; then
        compopt -o nospace 2>/dev/null || true
    fi
}

_vignoble_complete_parcelles() {
    _vignoble_dynamic_complete "${1:-vignoble}" complete-parcelles "$2" "$3" 0
}

_vignoble_try_complete_parcelles() {
    local bin="${1:-${COMP_WORDS[0]:-vignoble}}" cmd="$2"
    local raw_cur="" raw_prev=""
    _vignoble_extract_cur_prev

    case "$raw_prev" in
        -P|--parcelle)
            _vignoble_complete_parcelles "$bin" "$raw_cur" ""
            return 0
            ;;
    esac
    case "$raw_cur" in
        --parcelle=*)
            _vignoble_complete_parcelles "$bin" "$raw_cur" "--parcelle="
            return 0
            ;;
        -P=*)
            _vignoble_complete_parcelles "$bin" "$raw_cur" "-P="
            return 0
            ;;
    esac

    case "$cmd" in
        vignoble|vignoble__subcmd__list)
            case "$raw_prev" in
                -f|--filter)
                    _saisonnier_complete_labels "$bin" "$raw_cur" ""
                    return 0
                    ;;
            esac
            case "$raw_cur" in
                --filter=*)
                    _saisonnier_complete_labels "$bin" "$raw_cur" "--filter="
                    return 0
                    ;;
                -f=*)
                    _saisonnier_complete_labels "$bin" "$raw_cur" "-f="
                    return 0
                    ;;
            esac
            ;;
    esac

    case "$cmd" in
        vignoble__subcmd__list|vignoble__subcmd__uproot|vignoble__subcmd__visit)
            case "$raw_prev" in
                --by|--host|--repo|--status|--watch-interval|-n|--limit|-f|--filter)
                    return 1
                    ;;
            esac
            case "$raw_cur" in
                -*)
                    return 1
                    ;;
            esac
            _vignoble_complete_parcelles "$bin" "$raw_cur" ""
            if [[ ${#COMPREPLY[@]} -gt 0 || "$raw_cur" == *:* ]]; then
                return 0
            fi
            return 1
            ;;
    esac

    return 1
}
"#;
            let updated = script
                .replacen(
                    "            \",$1\")\n                cmd=\"vignoble\"",
                    "            \",$1\"|\",vignoble\"|\",vignoble-dev\"|\",vignoble-debug\")\n                cmd=\"vignoble\"",
                    1,
                )
                .replacen(
                    "            \",$1\")\n                cmd=\"cep\"",
                    "            \",$1\"|\",cep\"|\",cep-dev\"|\",cep-debug\")\n                cmd=\"cep\"",
                    1,
                )
                .replacen(
                    "\n    case \"${cmd}\" in\n        vignoble)",
                    "\n    if _vignoble_try_complete_parcelles \"$1\" \"$cmd\"; then\n        return 0\n    fi\n\n    case \"${cmd}\" in\n        vignoble)",
                    1,
                )
                .replacen(
                    "\n    case \"${cmd}\" in\n        cep)",
                    "\n    if _vignoble_try_complete_parcelles \"$1\" \"$cmd\"; then\n        return 0\n    fi\n\n    case \"${cmd}\" in\n        cep)",
                    1,
                );
            format!("{helper}\n{updated}")
        }
        Shell::Zsh => {
            let helper = r#"_vignoble_complete_parcelles() {
    local -a cands
    local cand
    while IFS= read -r cand; do
        [[ -z "$cand" ]] && continue
        cands+=("$cand")
    done < <(command "${service:-vignoble}" complete-parcelles -- "${PREFIX}" 2>/dev/null)
    (( ${#cands} )) && compadd -V vignoble_parcelles -Q -- "${cands[@]}"
}
"#;
            let mut out = String::with_capacity(script.len() + helper.len() + 256);
            out.push_str(helper);
            out.push('\n');
            for line in script.lines() {
                if (line.starts_with("'::parcelle -- ")
                    || line.starts_with(
                        "':target -- Target parcelle and optional cep in '\\''<parcelle>\\[\\:<cep>\\]'\\'' format:",
                    ))
                    && line.ends_with(":_default' \\")
                {
                    let rewritten =
                        line.replacen(":_default' \\", ":_vignoble_complete_parcelles' \\", 1);
                    out.push_str(&rewritten);
                    out.push('\n');
                } else {
                    let rewritten = line
                        .replace(":PARCELLE:_default", ":PARCELLE:_vignoble_complete_parcelles")
                        .replace(":FILTER:_default", ":FILTER:_saisonnier_complete_labels")
                        .replace(":SECS:_default", ":SECS:")
                        .replace(":LIMIT:_default", ":LIMIT:");
                    out.push_str(&rewritten);
                    out.push('\n');
                }
            }
            out
        }
        Shell::Fish => {
            let helper = r#"function __fish_vignoble_invoked_bin
    set -l fallback $argv[1]
    set -l tokens (commandline -opc)
    set -l raw_cmd (string match -r '^\S+' -- (string trim -- (commandline -p)))
    set -l bin $raw_cmd[1]
    if test -z "$bin"
        set bin $tokens[1]
    end
    if test -z "$bin"
        set bin $fallback
    end
    echo $bin
end

function __fish_vignoble_complete_parcelles
    set -l cur (string replace -r '^(-P|--parcelle)=' '' -- (commandline -ct))
    set -l bin (__fish_vignoble_invoked_bin vignoble)
    command "$bin" complete-parcelles -- "$cur" 2>/dev/null
end
"#;
            let mut out = String::with_capacity(script.len() + helper.len() + 512);
            out.push_str(helper);
            out.push('\n');
            for line in script.lines() {
                out.push_str(line);
                if line.ends_with(" -r") && line.contains(" -s P -l parcelle ") {
                    out.push_str(" -f -a \"(__fish_vignoble_complete_parcelles)\"");
                } else if line.starts_with("complete -c vignoble ") && line.ends_with(" -r") {
                    if line.contains(" -s f -l filter ") {
                        out.push_str(" -f -a \"(__fish_saisonnier_complete_labels)\"");
                    } else if line.contains(" -l watch-interval ")
                        || line.contains(" -s n -l limit ")
                    {
                        out.push_str(" -f");
                    }
                }
                out.push('\n');
            }
            for sub in ["list", "ls", "uproot", "rm", "visit"] {
                out.push_str(&format!(
                    "complete -c vignoble -n \"__fish_vignoble_using_subcommand {sub}\" -f -a \"(__fish_vignoble_complete_parcelles)\"\n"
                ));
            }
            out
        }
    }
}

fn register_flavor_completions(shell: Shell, script: &str) -> String {
    const TOOLS: [&str; 4] = ["vignoble", "sarment", "cep", "saisonnier"];
    let mut out = script.to_string();
    match shell {
        Shell::Bash => {
            for tool in TOOLS {
                out = out.replace(
                    &format!(" -o default {tool}\n"),
                    &format!(" -o default {tool} {tool}-dev {tool}-debug\n"),
                );
            }
        }
        Shell::Zsh => {
            for tool in TOOLS {
                out = out.replace(
                    &format!("compdef _{tool} {tool}"),
                    &format!("compdef _{tool} {tool} {tool}-dev {tool}-debug"),
                );
            }
        }
        Shell::Fish => {
            if !out.ends_with('\n') {
                out.push('\n');
            }
            for tool in TOOLS {
                out.push_str(&format!(
                    "complete -c {tool}-dev -w {tool}\ncomplete -c {tool}-debug -w {tool}\n"
                ));
            }
        }
    }
    out
}

pub fn render_completions(shell: Shell) -> String {
    let mut buf = Vec::new();
    let clap_shell = shell.to_clap_shell();

    let mut vignoble_cmd = Cli::command();
    generate(clap_shell, &mut vignoble_cmd, "vignoble", &mut buf);

    let mut sarment_cmd = sarment::build_cli();
    generate(clap_shell, &mut sarment_cmd, "sarment", &mut buf);

    let mut cep_cmd = cep::build_cli();
    generate(clap_shell, &mut cep_cmd, "cep", &mut buf);

    let mut saisonnier_buf = Vec::new();
    let mut saisonnier_cmd = saisonnier::build_cli();
    generate(
        clap_shell,
        &mut saisonnier_cmd,
        "saisonnier",
        &mut saisonnier_buf,
    );
    let saisonnier_raw = String::from_utf8_lossy(&saisonnier_buf);
    let saisonnier_enhanced =
        enhance_saisonnier_completion(shell, &saisonnier_cmd, &saisonnier_raw);

    let completions = String::from_utf8_lossy(&buf);
    let with_parcelles = enhance_parcelle_completion(
        shell,
        &format!("{completions}{}", saisonnier_enhanced.trim_end()),
    );
    register_flavor_completions(shell, &with_parcelles)
        .trim_end()
        .to_string()
}

#[cfg(test)]
mod tests {
    use crate::{render_shell_init, Shell};
    use std::process::Command;

    #[test]
    fn test_saisonnier_label_completion_wired_across_bash_zsh_and_fish() {
        let bash_out = render_shell_init(Shell::Bash, true);
        assert!(bash_out.contains("_vignoble_dynamic_complete()"));
        assert!(bash_out.contains("_saisonnier_complete_labels()"));
        assert!(bash_out.contains("_saisonnier_try_complete_labels()"));
        assert!(bash_out.contains("saisonnier|cancel|clean|edit|hold|label|list|unhold|wait)"));
        assert!(bash_out.contains("edit|enqueue|label|run|wait)"));
        assert!(bash_out.contains("vignoble|vignoble__subcmd__list)"));
        assert!(bash_out
            .contains("--by|--host|--repo|--status|--watch-interval|-n|--limit|-f|--filter)"));
        assert!(bash_out.contains(
            "running working blocked waiting paused completed no_changes dirty failed crashed cancelled queued ready held needs_fix"
        ));
        for flag in [
            "--watch",
            "--watch-interval",
            "--status",
            "--attention",
            "--needs-attention",
            "--unread",
            "--short",
            "--filter",
            "--limit",
            "--all",
        ] {
            assert!(
                bash_out.contains(flag),
                "missing Bash completion flag {flag}"
            );
        }
        assert!(
            bash_out.contains("if _saisonnier_try_complete_labels \"$1\" \"$cmd\" \"$cur\"; then")
        );
        assert!(
            !bash_out.contains("complete-labels:")
                && !bash_out.contains("saisonnier,complete-labels")
        );
        for tool in ["vignoble", "sarment", "cep", "saisonnier"] {
            assert!(
                bash_out.contains(&format!(" -o default {tool} {tool}-dev {tool}-debug\n")),
                "missing Bash -dev/-debug completion bindings for {tool}"
            );
        }

        let zsh_out = render_shell_init(Shell::Zsh, true);
        assert!(zsh_out.contains("_saisonnier_complete_labels()"));
        assert!(zsh_out.contains("_vignoble_complete_parcelles()"));
        assert!(zsh_out.contains("command \"${service:-saisonnier}\" complete-labels"));
        assert!(zsh_out.contains("command \"${service:-vignoble}\" complete-parcelles"));
        assert!(
            zsh_out.contains("compadd -V saisonnier_label_keys -Q -S '' -- \"${key_cands[@]}\"")
        );
        assert!(zsh_out.contains("compadd -V saisonnier_label_vals -Q -- \"${val_cands[@]}\""));
        assert!(zsh_out.contains(":FILTER:_saisonnier_complete_labels"));
        assert!(zsh_out.contains(":SPEC:_saisonnier_complete_labels"));
        assert!(zsh_out.contains(":PARCELLE:_vignoble_complete_parcelles"));
        assert!(zsh_out.contains(":TURN:"));
        assert!(zsh_out.contains(":SECS:"));
        assert!(zsh_out.contains(":LIMIT:"));
        assert!(zsh_out.contains(
            ":STATUS:(running working blocked waiting paused completed no_changes dirty failed crashed cancelled queued ready held needs_fix)"
        ));
        assert!(!zsh_out.contains(":FILTER:_default"));
        assert!(!zsh_out.contains(":SPEC:_default"));
        assert!(!zsh_out.contains(":PARCELLE:_default"));
        assert!(!zsh_out.contains(":TURN:_default"));
        assert!(!zsh_out.contains(":SECS:_default"));
        assert!(!zsh_out.contains(":LIMIT:_default"));
        for flag in [
            "--watch",
            "--watch-interval=",
            "--status=",
            "--attention",
            "--needs-attention",
            "--unread",
            "--short",
            "--filter=",
            "--limit=",
            "--all",
        ] {
            assert!(zsh_out.contains(flag), "missing Zsh completion flag {flag}");
        }
        assert!(zsh_out.contains("'*:specs -- "));
        assert!(!zsh_out.contains("'*::specs -- "));
        // wait -l and --label aliases are wired in Zsh.
        assert!(zsh_out.contains("'*-l+[Filter queued tasks and runs by label (e.g. key\\:value, key\\:v1,v2, key, -key, -key\\:v1,v2)]:FILTER:_saisonnier_complete_labels'"));
        assert!(zsh_out.contains("'*--label=[Filter queued tasks and runs by label (e.g. key\\:value, key\\:v1,v2, key, -key, -key\\:v1,v2)]:FILTER:_saisonnier_complete_labels'"));
        for tool in ["vignoble", "sarment", "cep", "saisonnier"] {
            assert!(
                zsh_out.contains(&format!("compdef _{tool} {tool} {tool}-dev {tool}-debug")),
                "missing Zsh -dev/-debug compdef bindings for {tool}"
            );
        }

        let fish_out = render_shell_init(Shell::Fish, true);
        assert!(fish_out.contains("function __fish_vignoble_invoked_bin"));
        assert!(fish_out.contains("function __fish_saisonnier_complete_labels"));
        assert!(fish_out.contains("function __fish_vignoble_complete_parcelles"));
        assert!(fish_out.contains("command \"$bin\" complete-labels -- \"$cur\" $tokens"));
        assert!(fish_out.contains("command \"$bin\" complete-parcelles -- \"$cur\""));
        assert!(
            fish_out.contains(
                "complete -c saisonnier -n \"__fish_saisonnier_needs_command\" -s f -l filter"
            ) && fish_out.contains("-r -f -a \"(__fish_saisonnier_complete_labels)\""),
            "missing top-level Fish filter completion"
        );
        for cond in [
            "__fish_vignoble_needs_command",
            "__fish_vignoble_using_subcommand list",
            "__fish_vignoble_using_subcommand ls",
        ] {
            assert!(
                fish_out.contains(&format!(
                    "complete -c vignoble -n \"{cond}\" -s f -l filter -d 'Filter tasks and runs by label (e.g. key:value, key:v1,v2, key, -key, -key:v1,v2)' -r -f -a \"(__fish_saisonnier_complete_labels)\""
                )),
                "missing Fish vignoble filter completion for {cond}"
            );
            assert!(
                fish_out.contains(&format!(
                    "complete -c vignoble -n \"{cond}\" -l watch-interval -d 'Refresh interval in seconds for --watch (default: 10, implies --watch)' -r -f"
                )),
                "missing Fish vignoble watch-interval -f for {cond}"
            );
            assert!(
                fish_out.contains(&format!(
                    "complete -c vignoble -n \"{cond}\" -s n -l limit -d 'Maximum number of recent runs to display per parcelle' -r -f"
                )),
                "missing Fish vignoble limit -f for {cond}"
            );
        }
        assert!(fish_out.contains(
            "complete -c saisonnier -n \"__fish_saisonnier_needs_command\" -l watch-interval -d 'Refresh interval in seconds for --watch (default: 10, implies --watch)' -r -f"
        ));
        for sub in ["list", "status", "ls"] {
            assert!(
                fish_out.contains(&format!(
                    "complete -c saisonnier -n \"__fish_saisonnier_using_subcommand {sub}\" -l watch-interval -d 'Refresh interval in seconds for --watch (default: 10, implies --watch)' -r -f"
                )),
                "missing Fish saisonnier watch-interval -f for {sub}"
            );
            assert!(
                fish_out.contains(&format!(
                    "complete -c saisonnier -n \"__fish_saisonnier_using_subcommand {sub}\" -s n -l limit -d 'Maximum number of recent runs to display' -r -f"
                )),
                "missing Fish saisonnier limit -f for {sub}"
            );
        }
        for sub in [
            "list", "status", "ls", "edit", "hold", "unhold", "label", "cancel", "stop", "clean",
            "rm", "prune", "wait",
        ] {
            assert!(
                fish_out.contains(&format!(
                    "complete -c saisonnier -n \"__fish_saisonnier_using_subcommand {sub}\" -s f"
                )) && fish_out.contains("-f -a \"(__fish_saisonnier_complete_labels)\""),
                "missing Fish filter completion for {sub}"
            );
        }
        assert!(fish_out.contains(
            "complete -c saisonnier -n \"__fish_saisonnier_using_subcommand wait\" -s f -s l -l filter -l label"
        ));
        for sub in ["run", "enqueue", "add", "edit", "label"] {
            assert!(
                fish_out.contains(&format!(
                    "complete -c saisonnier -n \"__fish_saisonnier_using_subcommand {sub}\" -s l -l label"
                )),
                "missing Fish label completion for {sub}"
            );
        }
        assert!(fish_out.contains(
            "complete -c saisonnier -n \"__fish_saisonnier_using_subcommand label\" -f -a \"(__fish_saisonnier_complete_labels)\""
        ));
        assert!(fish_out.contains(
            "complete -c saisonnier -n \"__fish_saisonnier_using_subcommand logs\" -s t -l turn"
        ));
        for tool in ["vignoble", "sarment", "cep", "saisonnier"] {
            assert!(
                fish_out.contains(&format!("complete -c {tool}-dev -w {tool}\n"))
                    && fish_out.contains(&format!("complete -c {tool}-debug -w {tool}")),
                "missing Fish -dev/-debug completion wrappers for {tool}"
            );
        }
    }

    #[test]
    fn test_bash_label_completion_handles_separators_inline_equals_commas_aliases_and_globs() {
        let dir = std::env::temp_dir().join(format!(
            "vignoble-bash-label-comp-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Create files in the working directory to verify glob characters in label values
        // are never expanded against filesystem entries.
        std::fs::write(dir.join("matched-file-1.txt"), "x").unwrap();
        std::fs::write(dir.join("matched-file-2.txt"), "x").unwrap();

        let stub_bin = dir.join("saisonnier");
        std::fs::write(
            &stub_bin,
            r#"#!/bin/sh
if [ "$1" = "complete-labels" ]; then
    shift
    if [ "$1" = "--" ]; then
        shift
    fi
    raw="$1"
    case "$raw" in
        "")
            printf "feature:\nenv:\n"
            ;;
        "fea")
            printf "feature:\n"
            ;;
        "-fea")
            printf -- "-feature:\n"
            ;;
        "+fea")
            printf "+feature:\n"
            ;;
        "feature:")
            printf "feature:auth\nfeature:billing\n"
            ;;
        "feature:a")
            printf "feature:auth\n"
            ;;
        "+feature:a")
            printf "+feature:auth\n"
            ;;
        "feature:auth,b")
            printf "feature:auth,billing\n"
            ;;
        "glob:")
            printf "glob:matched-file-*\n"
            ;;
    esac
elif [ "$1" = "complete-parcelles" ]; then
    shift
    if [ "$1" = "--" ]; then
        shift
    fi
    raw="$1"
    case "$raw" in
        "")
            printf "dd-source\nweb-ui\n"
            ;;
        "web")
            printf "web-ui\n"
            ;;
        "web-ui:s")
            printf "web-ui:syrah\n"
            ;;
    esac
fi
"#,
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&stub_bin).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&stub_bin, perms).unwrap();
            std::os::unix::fs::symlink(&stub_bin, dir.join("saisonnier-dev")).unwrap();
            std::os::unix::fs::symlink(&stub_bin, dir.join("vignoble")).unwrap();
            std::os::unix::fs::symlink(&stub_bin, dir.join("cep")).unwrap();
        }

        let script_path = dir.join("completion.bash");
        std::fs::write(&script_path, render_shell_init(Shell::Bash, true)).unwrap();

        let test_driver = r#"
set -e
source "$1"

run_case() {
    local line="$1"
    shift
    COMP_LINE="$line"
    COMP_POINT="${#COMP_LINE}"
    COMP_WORDS=("$@")
    COMP_CWORD=$(( ${#COMP_WORDS[@]} - 1 ))
    COMPREPLY=()
    local fn="_saisonnier"
    case "${COMP_WORDS[0]}" in
        vignoble*) fn="_vignoble" ;;
        cep*) fn="_cep" ;;
    esac
    "$fn" "${COMP_WORDS[0]}" "${COMP_WORDS[COMP_CWORD]}" "${COMP_WORDS[COMP_CWORD-1]}" || true
    printf "%s =>" "$line"
    for item in "${COMPREPLY[@]}"; do
        printf " [%s]" "$item"
    done
    printf "\n"
}

run_case "saisonnier -f fea" saisonnier -f fea
run_case "saisonnier -f feature:" saisonnier -f feature :
run_case "saisonnier --filter=feature:a" saisonnier --filter = feature : a
run_case "saisonnier-dev -f fea" saisonnier-dev -f fea
run_case "saisonnier-dev list -f feature:a" saisonnier-dev list -f feature : a
run_case "saisonnier -P web" saisonnier -P web
run_case "saisonnier list --parcelle=web" saisonnier list --parcelle = web
run_case "cep -P web" cep -P web
run_case "vignoble list --by h" vignoble list --by h
run_case "vignoble -f fea" vignoble -f fea
run_case "vignoble --filter=feature:a" vignoble --filter = feature : a
run_case "vignoble list -f fea" vignoble list -f fea
run_case "vignoble list -f feature:a" vignoble list -f feature : a
run_case "vignoble list --filter=feature:a" vignoble list --filter = feature : a
run_case "vignoble list --status " vignoble list --status ""
run_case "vignoble list --status r" vignoble list --status r
run_case "vignoble list --status web" vignoble list --status web
run_case "vignoble list --limit web" vignoble list --limit web
run_case "vignoble list -n web" vignoble list -n web
run_case "vignoble list --watch-interval web" vignoble list --watch-interval web
run_case "vignoble visit web" vignoble visit web
run_case "vignoble visit web-ui:s" vignoble visit web-ui : s
run_case "saisonnier list -f fea" saisonnier list -f fea
run_case "saisonnier list -f feature:" saisonnier list -f feature :
run_case "saisonnier list -f feature:a" saisonnier list -f feature : a
run_case "saisonnier list --filter=fea" saisonnier list --filter = fea
run_case "saisonnier list --filter=" saisonnier list --filter =
run_case "saisonnier list --filter=feature:a" saisonnier list --filter = feature : a
run_case "saisonnier list -f feature:auth,b" saisonnier list -f feature : auth,b
run_case "saisonnier list -f -fea" saisonnier list -f -fea
run_case "saisonnier ls -f fea" saisonnier ls -f fea
run_case "saisonnier add -l fea" saisonnier add -l fea
run_case "saisonnier wait -l feature:a" saisonnier wait -l feature : a
run_case "saisonnier wait --label=feature:a" saisonnier wait --label = feature : a
run_case "saisonnier label syrah +fea" saisonnier label syrah +fea
run_case "saisonnier label syrah +feature:a" saisonnier label syrah +feature : a
run_case "saisonnier list -f glob:" saisonnier list -f glob :
"#;

        let path_env = format!(
            "{}:{}",
            dir.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let output = Command::new("bash")
            .current_dir(&dir)
            .env("PATH", path_env)
            .arg("-c")
            .arg(test_driver)
            .arg("bash")
            .arg(&script_path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "bash completion test failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        let expected = "\
saisonnier -f fea => [feature:]
saisonnier -f feature: => [auth] [billing]
saisonnier --filter=feature:a => [auth]
saisonnier-dev -f fea => [feature:]
saisonnier-dev list -f feature:a => [auth]
saisonnier -P web => [web-ui]
saisonnier list --parcelle=web => [web-ui]
cep -P web => [web-ui]
vignoble list --by h => [host]
vignoble -f fea => [feature:]
vignoble --filter=feature:a => [auth]
vignoble list -f fea => [feature:]
vignoble list -f feature:a => [auth]
vignoble list --filter=feature:a => [auth]
vignoble list --status  => [running] [working] [blocked] [waiting] [paused] [completed] [no_changes] [dirty] [failed] [crashed] [cancelled] [queued] [ready] [held] [needs_fix]
vignoble list --status r => [running] [ready]
vignoble list --status web =>
vignoble list --limit web =>
vignoble list -n web =>
vignoble list --watch-interval web =>
vignoble visit web => [web-ui]
vignoble visit web-ui:s => [syrah]
saisonnier list -f fea => [feature:]
saisonnier list -f feature: => [auth] [billing]
saisonnier list -f feature:a => [auth]
saisonnier list --filter=fea => [feature:]
saisonnier list --filter= => [feature:] [env:]
saisonnier list --filter=feature:a => [auth]
saisonnier list -f feature:auth,b => [auth,billing]
saisonnier list -f -fea => [-feature:]
saisonnier ls -f fea => [feature:]
saisonnier add -l fea => [feature:]
saisonnier wait -l feature:a => [auth]
saisonnier wait --label=feature:a => [auth]
saisonnier label syrah +fea => [+feature:]
saisonnier label syrah +feature:a => [auth]
saisonnier list -f glob: => [matched-file-*]
";
        assert_eq!(stdout, expected);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
