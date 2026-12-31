//! Plan-mode read-only shell policy.

use pir_builtin_mode::readonly_bash_violation;

#[test]
fn allows_repository_inspection() {
    for command in [
        "git status",
        "git status --short",
        "git diff --stat",
        "git log --oneline -5",
        "git show HEAD:src/main.rs",
        "git rev-parse HEAD",
        "git branch",
        "git branch --list",
        "git branch -a",
        "git branch -v",
        "ls",
        "ls -la src",
        "pwd",
        "cat Cargo.toml",
        "head -20 src/main.rs",
        "wc -l src/main.rs",
    ] {
        assert_eq!(readonly_bash_violation(command), None, "{command}");
    }
}

#[test]
fn refuses_anything_that_can_write_or_escape() {
    for command in [
        "rm -rf /",
        "git status; rm -rf .",
        "git status && rm -rf .",
        "git status | sh",
        "git log > out.txt",
        "git status $(whoami)",
        "bash -c 'rm -rf .'",
        "git -c core.pager=less log",
        "git diff --output=x",
        "git diff --no-index a b",
        "git --git-dir=.git status",
        // `git branch` is only read-only when listing: these mutate refs (or
        // create a branch) and must be refused in plan mode.
        "git branch -D main",
        "git branch -d main",
        "git branch -m old new",
        "git branch -M old new",
        "git branch -f main HEAD",
        "git branch --delete main",
        "git branch --move old new",
        "git branch --force main HEAD",
        "git branch --set-upstream-to=origin/main",
        "git branch newbranch",
        "ls /etc",
        "cat ../secret",
        "cat ~/.ssh/id_rsa",
        "git show HEAD:\"a b\"",
        "",
    ] {
        assert!(
            readonly_bash_violation(command).is_some(),
            "{command} must be refused"
        );
    }
}
