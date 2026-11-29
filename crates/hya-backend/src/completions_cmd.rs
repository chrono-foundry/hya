//! `hya completions <bash|zsh|fish|powershell>`: generate shell completion
//! scripts dynamically from the live `clap::Command` tree (including enabled
//! bundle-contributed commands).

use std::fmt::Write as _;

use clap::Command;

use crate::cli_args::CompletionShell;

/// Render a completion script for `shell` from `root`.
pub(crate) fn render(shell: CompletionShell, root: &Command) -> String {
    match shell {
        CompletionShell::Bash => render_bash(root),
        CompletionShell::Zsh => render_zsh(root),
        CompletionShell::Fish => render_fish(root),
        CompletionShell::Powershell => render_powershell(root),
    }
}

fn visible_subcommands(cmd: &Command) -> Vec<&Command> {
    cmd.get_subcommands()
        .filter(|sub| !sub.is_hide_set() && sub.get_name() != "help")
        .collect()
}

fn flag_tokens(cmd: &Command) -> Vec<String> {
    let mut out = Vec::new();
    for arg in cmd.get_arguments() {
        if arg.is_hide_set() {
            continue;
        }
        if let Some(long) = arg.get_long() {
            out.push(format!("--{long}"));
        }
        if let Some(short) = arg.get_short() {
            out.push(format!("-{short}"));
        }
    }
    out.push("--help".into());
    out.sort();
    out.dedup();
    out
}

fn collect_paths<'a>(cmd: &'a Command, prefix: &[&str], out: &mut Vec<(Vec<String>, &'a Command)>) {
    out.push((prefix.iter().map(|s| (*s).to_string()).collect(), cmd));
    for sub in visible_subcommands(cmd) {
        let mut next = prefix.to_vec();
        next.push(sub.get_name());
        collect_paths(sub, &next, out);
    }
}

fn render_bash(root: &Command) -> String {
    let bin = root.get_name();
    let mut nodes = Vec::new();
    collect_paths(root, &[], &mut nodes);

    let mut out = String::new();
    let _ = writeln!(out, "# bash completion for {bin}");
    let _ = writeln!(out, "_{bin}_completions() {{");
    let _ = writeln!(out, "    local cur path=\"\" word");
    let _ = writeln!(out, "    cur=\"${{COMP_WORDS[COMP_CWORD]}}\"");
    let _ = writeln!(out, "    for ((i=1; i<COMP_CWORD; i++)); do");
    let _ = writeln!(out, "        word=\"${{COMP_WORDS[i]}}\"");
    let _ = writeln!(out, "        [[ \"$word\" == -* ]] && continue");
    let _ = writeln!(out, "        path=\"${{path:+$path }}$word\"");
    let _ = writeln!(out, "    done");
    let _ = writeln!(out, "    case \"$path\" in");
    for (path, cmd) in &nodes {
        let key = path.join(" ");
        let mut words: Vec<String> = visible_subcommands(cmd)
            .into_iter()
            .map(|s| s.get_name().to_string())
            .collect();
        words.extend(flag_tokens(cmd));
        let _ = writeln!(
            out,
            "        \"{key}\") COMPREPLY=( $(compgen -W \"{}\" -- \"$cur\") ) ;;",
            words.join(" ")
        );
    }
    let _ = writeln!(out, "        *) COMPREPLY=() ;;");
    let _ = writeln!(out, "    esac");
    let _ = writeln!(out, "}}");
    let _ = writeln!(out, "complete -F _{bin}_completions {bin}");
    out
}

fn escape_single(text: &str) -> String {
    text.replace('\'', "'\\''")
}

fn render_zsh(root: &Command) -> String {
    let bin = root.get_name();
    let mut nodes = Vec::new();
    collect_paths(root, &[], &mut nodes);

    let mut out = String::new();
    let _ = writeln!(out, "#compdef {bin}");
    let _ = writeln!(out, "_{bin}() {{");
    let _ = writeln!(out, "    local -a subcmds opts");
    let _ = writeln!(out, "    local path=\"\" i word");
    let _ = writeln!(out, "    for ((i=2; i<CURRENT; i++)); do");
    let _ = writeln!(out, "        word=\"${{words[i]}}\"");
    let _ = writeln!(out, "        [[ \"$word\" == -* ]] && continue");
    let _ = writeln!(out, "        path=\"${{path:+$path }}$word\"");
    let _ = writeln!(out, "    done");
    let _ = writeln!(out, "    case \"$path\" in");
    for (path, cmd) in &nodes {
        let key = path.join(" ");
        let subs: Vec<String> = visible_subcommands(cmd)
            .into_iter()
            .map(|sub| {
                let about = sub
                    .get_about()
                    .map(|s| s.to_string())
                    .unwrap_or_default()
                    .replace(':', "\\:");
                format!("'{}:{}'", sub.get_name(), escape_single(&about))
            })
            .collect();
        let flags: Vec<String> = flag_tokens(cmd)
            .into_iter()
            .map(|flag| format!("'{flag}'"))
            .collect();
        let _ = writeln!(out, "        '{key}')");
        if !subs.is_empty() {
            let _ = writeln!(out, "            subcmds=({})", subs.join(" "));
            let _ = writeln!(out, "            _describe 'command' subcmds");
        }
        if !flags.is_empty() {
            let _ = writeln!(out, "            opts=({})", flags.join(" "));
            let _ = writeln!(out, "            _arguments $opts");
        }
        let _ = writeln!(out, "            ;;");
    }
    let _ = writeln!(out, "    esac");
    let _ = writeln!(out, "}}");
    let _ = writeln!(out, "compdef _{bin} {bin}");
    out
}

fn render_fish(root: &Command) -> String {
    let bin = root.get_name();
    let mut nodes = Vec::new();
    collect_paths(root, &[], &mut nodes);

    let mut out = String::new();
    let _ = writeln!(out, "# fish completion for {bin}");
    for (path, cmd) in &nodes {
        let cond = if path.is_empty() {
            "__fish_use_subcommand".to_string()
        } else {
            let mut parts: Vec<String> = path
                .iter()
                .map(|seg| format!("__fish_seen_subcommand_from {seg}"))
                .collect();
            let children: Vec<&str> = visible_subcommands(cmd)
                .into_iter()
                .map(Command::get_name)
                .collect();
            if !children.is_empty() {
                parts.push(format!(
                    "not __fish_seen_subcommand_from {}",
                    children.join(" ")
                ));
            }
            parts.join("; and ")
        };
        for sub in visible_subcommands(cmd) {
            let about = sub
                .get_about()
                .map(|s| s.to_string())
                .unwrap_or_default();
            let _ = writeln!(
                out,
                "complete -c {bin} -f -n '{cond}' -a '{}' -d '{}'",
                sub.get_name(),
                escape_single(&about)
            );
        }
        for arg in cmd.get_arguments() {
            if arg.is_hide_set() {
                continue;
            }
            let help = arg
                .get_help()
                .map(|s| s.to_string())
                .unwrap_or_default();
            let mut line = format!("complete -c {bin} -n '{cond}'");
            if let Some(long) = arg.get_long() {
                let _ = write!(line, " -l {long}");
            }
            if let Some(short) = arg.get_short() {
                let _ = write!(line, " -s {short}");
            }
            if !help.is_empty() {
                let _ = write!(line, " -d '{}'", escape_single(&help));
            }
            let _ = writeln!(out, "{line}");
        }
    }
    out
}

fn render_powershell(root: &Command) -> String {
    let bin = root.get_name();
    let mut nodes = Vec::new();
    collect_paths(root, &[], &mut nodes);

    let mut out = String::new();
    let _ = writeln!(out, "# PowerShell completion for {bin}");
    let _ = writeln!(
        out,
        "Register-ArgumentCompleter -Native -CommandName '{bin}' -ScriptBlock {{"
    );
    let _ = writeln!(out, "    param($wordToComplete, $commandAst, $cursorPosition)");
    let _ = writeln!(
        out,
        "    $tokens = $commandAst.CommandElements | Select-Object -Skip 1 | ForEach-Object {{ $_.Extent.Text }}"
    );
    let _ = writeln!(
        out,
        "    $path = ($tokens | Where-Object {{ $_ -notlike '-*' -and $_ -ne $wordToComplete }}) -join ' '"
    );
    let _ = writeln!(out, "    $candidates = switch ($path) {{");
    for (path, cmd) in &nodes {
        let key = path.join(" ");
        let mut words: Vec<String> = visible_subcommands(cmd)
            .into_iter()
            .map(|s| format!("'{}'", s.get_name()))
            .collect();
        words.extend(flag_tokens(cmd).into_iter().map(|f| format!("'{f}'")));
        let _ = writeln!(out, "        '{key}' {{ @({}) }}", words.join(", "));
    }
    let _ = writeln!(out, "        default {{ @() }}");
    let _ = writeln!(out, "    }}");
    let _ = writeln!(
        out,
        "    $candidates | Where-Object {{ $_ -like \"$wordToComplete*\" }} | ForEach-Object {{"
    );
    let _ = writeln!(
        out,
        "        [System.Management.Automation.CompletionResult]::new($_, $_, 'ParameterValue', $_)"
    );
    let _ = writeln!(out, "    }}");
    let _ = writeln!(out, "}}");
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use clap::CommandFactory as _;

    use super::*;
    use crate::cli_args::Cli;

    #[test]
    fn renders_non_empty_scripts_for_all_shells() {
        let cmd = Cli::command();
        for (shell, marker) in [
            (CompletionShell::Bash, "complete -F _hya_completions hya"),
            (CompletionShell::Zsh, "#compdef hya"),
            (CompletionShell::Fish, "complete -c hya"),
            (CompletionShell::Powershell, "Register-ArgumentCompleter"),
        ] {
            let script = render(shell, &cmd);
            assert!(script.contains(marker), "{shell:?}:\n{script}");
            assert!(script.contains("server"), "{shell:?}");
            assert!(script.contains("relay"), "{shell:?}");
        }
    }
}
