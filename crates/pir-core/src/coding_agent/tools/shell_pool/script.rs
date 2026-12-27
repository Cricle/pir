use super::*;

// ---------------------------------------------------------------------------
// Command-script composition
// ---------------------------------------------------------------------------

/// Single-quote a value for bash: `'` becomes `'\''`.
pub(in crate::coding_agent::tools) fn bash_single_quoted(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// The per-command PI_* environment replay (upstream `resolveSpawnContext`):
/// previous values are always cleared first, then the session's are set.
pub(in crate::coding_agent::tools) fn bash_env_lines(
    session_env: Option<&ToolSessionEnv>,
) -> String {
    let mut lines = String::from(
        "unset PI_SESSION_ID PI_SESSION_FILE PI_PROVIDER PI_MODEL PI_REASONING_LEVEL\n",
    );
    if let Some(env) = session_env {
        let mut exports: Vec<(&str, String)> = Vec::new();
        if let Some(session_id) = env.session_id.as_deref().filter(|id| !id.is_empty()) {
            exports.push(("PI_SESSION_ID", session_id.to_owned()));
        }
        if let Some(session_file) = &env.session_file {
            exports.push((
                "PI_SESSION_FILE",
                session_file.to_string_lossy().into_owned(),
            ));
        }
        exports.push(("PI_PROVIDER", env.model.provider.to_string()));
        exports.push(("PI_MODEL", env.model.id.clone()));
        exports.push(("PI_REASONING_LEVEL", env.thinking.wire_key().to_string()));
        for (name, value) in exports {
            lines.push_str(&format!("export {name}={}\n", bash_single_quoted(&value)));
        }
    }
    lines
}

/// One pooled bash command:
/// ```text
/// (
/// unset PI_*; export PI_*...
/// cd '<cwd>' || exit $?
/// <command>
/// ) > '<output-file>' 2>&1 < /dev/null
/// __pir_rc=$?
/// printf '\036%s:<nonce>\036' "$__pir_rc"
/// unset __pir_rc
/// ```
/// The subshell isolates all state; the stdin redirect reproduces upstream's
/// stdin-ignored spawn (commands reading stdin see EOF instead of eating the
/// command channel); `cd` failure (only possible in a deleted-dir race, the
/// caller checks `is_dir` first) exits the subshell non-zero instead of
/// running the command in the wrong directory.
///
/// When the pool created a per-invocation [`OutputChannel`], the subshell's
/// stdout *and* stderr are redirected into it. That is what attributes output
/// to the invocation that produced it: a `( … ) &` background job inherits
/// this redirect, so a straggler it writes after the call ends lands in its
/// own call's file (unlinked by then), not in the next call's capture.
///
/// The completion nonce is a **per-invocation** random string carried only by
/// the literal in the `printf` line, which the shell reads AFTER the subshell
/// has exited. It is deliberately not embedded in any variable name and not
/// stored in a variable at all: a forked child inherits the parent shell's
/// variables, so a per-member token spelled into `__pir_rc_<token>` (the
/// earlier shape) let any command list its environment, recover the token and
/// print a forged sentinel that terminated the wait early with a fake exit
/// code. The subshell's own stdin is `/dev/null`, so the not-yet-read tail of
/// the script — the only place the nonce exists while the command runs — is
/// not readable from inside it either.
///
/// Portability caveat (documented, not reproducible on Windows): the script
/// and the nonce-bearing tail share the member's stdin, so if a member were
/// ever spawned with **file-backed** stdin (`bash < script`) instead of the
/// pool's pipe, a forked child on Unix could read the remaining script through
/// `/proc/$PPID/fd/0` and learn the nonce literal before the shell consumes
/// it. Production members are spawned with `stdin(piped)`, the command
/// subshell's stdin is the null device, and the Windows bash/brush members
/// were probed safe; the risk is the stdin channel shape, not any current
/// call site.
///
/// Mitigation if the spawn ever changes: put the nonce on a channel a
/// descendant **cannot inherit**, or close the descriptor in the child. A
/// dedicated fd is NOT sufficient by itself: descriptors are inherited across
/// `fork`, and the subshell's `< /dev/null` only rebinds fd 0. `exec 3<script`
/// followed by `( cat <&3 ) </dev/null` still prints the script — fd 3 stays
/// open across the subshell. A new fd only helps if the subshell explicitly
/// closes it (`exec 3<&-`) before running the command, or if the control data
/// is delivered over a channel no descendant can reach (e.g. a pipe only the
/// parent reads, or a path the command cannot open).
///
/// `null_device` is the shell-visible null path: MSYS bash understands
/// `/dev/null`, while brush on Windows opens `NUL` (its special-file hook
/// only recognizes absolute `/dev/null`, which a bare `/dev/null` is not on
/// Windows). The caller picks it from the member that will run the script.
pub(in crate::coding_agent::tools) fn compose_bash_script(
    cwd: &Path,
    command: &str,
    session_env: Option<&ToolSessionEnv>,
    nonce: &str,
    null_device: &str,
    output_file: Option<&Path>,
) -> String {
    // After the sentinel the member `cd`s back to the process temp root: the
    // member is long-lived, and on Windows a process pins its current
    // directory against deletion — parking it in the last call's cwd would
    // make a caller's temp-dir cleanup fail with "file in use" (the pool
    // never persists cwd across calls anyway; every command re-cds first).
    let park = bash_single_quoted(&std::env::temp_dir().to_string_lossy());
    let output_redirect = match output_file {
        Some(path) => format!("> {} 2>&1 ", bash_single_quoted(&path.to_string_lossy())),
        None => String::new(),
    };
    format!(
        "(\n{}cd {} || exit $?\n{}\n) {output_redirect}< {null_device}\n__pir_rc=$?\nprintf '\\036%s:{nonce}\\036' \"$__pir_rc\"\nunset __pir_rc\ncd {park} 2>{null_device} || true\n",
        bash_env_lines(session_env),
        bash_single_quoted(&cwd.to_string_lossy()),
        command,
    )
}

/// Compose the one pooled bash command script (see [`compose_bash_script`]).
pub(in crate::coding_agent::tools) fn compose_script(
    cwd: &Path,
    command: &str,
    session_env: Option<&ToolSessionEnv>,
    nonce: &str,
    embedded: bool,
    output_file: Option<&Path>,
) -> String {
    compose_bash_script(
        cwd,
        command,
        session_env,
        nonce,
        bash_null_device(embedded),
        output_file,
    )
}

/// A fresh per-invocation sentinel nonce (32 hex characters from a v4 UUID).
pub(in crate::coding_agent::tools) fn fresh_nonce() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// The null device a bash member can open: MSYS bash understands `/dev/null`;
/// brush on Windows needs `NUL` (its special-file hook only rewrites absolute
/// `/dev/null`, and a bare `/dev/null` is not absolute there — the redirect
/// would fail with ENOENT on every command). Everywhere else `/dev/null`.
pub(in crate::coding_agent::tools) fn bash_null_device(embedded: bool) -> &'static str {
    if embedded && cfg!(windows) {
        "NUL"
    } else {
        "/dev/null"
    }
}
