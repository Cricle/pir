//! Strict read-only shell policy for plan mode.
//!
//! Plan mode needs `git status/diff/log/show` and a way to list the workspace,
//! but a general `bash` tool there would defeat the read-only fence. This
//! validator is deliberately narrow: a fixed program/subcommand set, no shell
//! metacharacters, no quoting tricks, and no absolute or parent-relative
//! paths. Anything it does not recognize is refused with a reason the model
//! can act on.

/// `None` when `command` is an allowed read-only invocation; otherwise the
/// reason it was refused.
pub fn readonly_bash_violation(command: &str) -> Option<String> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return Some("empty command".to_owned());
    }
    // No chaining, substitution, redirection, quoting or escapes: the point is
    // that the argv below is exactly what runs.
    if let Some(ch) = trimmed.chars().find(|ch| {
        matches!(
            ch,
            ';' | '&'
                | '|'
                | '>'
                | '<'
                | '`'
                | '$'
                | '('
                | ')'
                | '{'
                | '}'
                | '"'
                | '\''
                | '\\'
                | '\n'
                | '\r'
        )
    }) {
        return Some(format!(
            "shell metacharacter `{ch}` is not allowed in plan mode"
        ));
    }
    let tokens: Vec<&str> = trimmed.split_whitespace().collect();
    let program = tokens[0];
    let args = &tokens[1..];
    // Reject paths that leave the workspace before looking at the program.
    if let Some(argument) = args.iter().find(|argument| {
        argument.starts_with('/') || argument.starts_with('~') || argument.contains("..")
    }) {
        return Some(format!("path `{argument}` is outside the workspace scope"));
    }
    match program {
        "pwd" => (args.is_empty())
            .then_some(())
            .map_or_else(|| Some("pwd takes no arguments".to_owned()), |_| None),
        "ls" => {
            const ALLOWED: &[&str] = &["-a", "-l", "-la", "-al", "-1", "-h", "-lh", "-hl"];
            if let Some(flag) = args.iter().find(|arg| arg.starts_with('-') && !ALLOWED.contains(arg)) {
                return Some(format!("ls flag `{flag}` is not allowed"));
            }
            None
        }
        "cat" | "head" | "tail" | "wc" => {
            if args.is_empty() {
                // No argument reads stdin and can wedge the turn.
                Some(format!("{program} needs a file argument"))
            } else {
                None
            }
        }
        "git" => {
            let Some(subcommand) = args.first().copied() else {
                return Some("git needs a subcommand".to_owned());
            };
            const ALLOWED: &[&str] = &[
                "status",
                "diff",
                "log",
                "show",
                "rev-parse",
                "ls-files",
                "grep",
                "branch",
            ];
            if !ALLOWED.contains(&subcommand) {
                return Some(format!(
                    "git subcommand `{subcommand}` is not read-only in plan mode"
                ));
            }
            // Options that can redirect output, load config, run an external
            // pager/differ, or point git at another repository.
            const FORBIDDEN_OPTIONS: &[&str] = &[
                "-c",
                "-C",
                "--exec-path",
                "--output",
                "--upload-pack",
                "--receive-pack",
                "--git-dir",
                "--work-tree",
                "--namespace",
                "--config-env",
                "--ext-diff",
                "--textconv",
                "--no-index",
                "--open-files-in-pager",
                "-O",
            ];
            if let Some(option) = args.iter().find(|arg| {
                FORBIDDEN_OPTIONS
                    .iter()
                    .any(|forbidden| arg.to_string() == forbidden.to_string() || arg.starts_with(&format!("{forbidden}=")))
            }) {
                return Some(format!("git option `{option}` is not allowed"));
            }
            if subcommand == "branch" {
                // `git branch` is only read-only when listing. A bare positional
                // names a branch to CREATE, and `-d/-D/-m/-M/-f/--delete/
                // --move/--force/--set-upstream-to` mutate refs — `git branch -D
                // main` deletes a branch. Plan mode's fence must not write the
                // repository, so only an explicit listing flag set is admitted
                // (patterns after `--list` included: a plain positional could
                // also create a branch, so positionals are refused).
                const ALLOWED_BRANCH_FLAGS: &[&str] = &[
                    "-l",
                    "--list",
                    "-a",
                    "--all",
                    "-r",
                    "--remotes",
                    "-v",
                    "-vv",
                    "--verbose",
                    "--show-current",
                    "--no-color",
                    "--no-column",
                    "--omit-empty",
                ];
                if let Some(argument) = args[1..]
                    .iter()
                    .find(|argument| !ALLOWED_BRANCH_FLAGS.contains(argument))
                {
                    return Some(format!(
                        "git branch argument `{argument}` is not a read-only listing flag"
                    ));
                }
            }
            None
        }
        other => Some(format!(
            "`{other}` is not allowed in plan mode; use git status/diff/log/show, ls, pwd, cat, head, tail, or wc"
        )),
    }
}
