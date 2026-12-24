//! One test per bug in the original shell. Each of them fails on that version:
//!
//! ```text
//! git worktree add /tmp/original 54b4979
//! cargo build --release --manifest-path /tmp/original/Cargo.toml
//! PITOT_TEST_BIN=/tmp/original/target/release/codecrafters-shell \
//!     cargo test --test regressions
//! ```
//!
//! The original has no `-c`, so scripts go through standard input. It also has
//! no `$?`: a wrong status can only be seen in the status of the shell itself.

mod common;
use common::{Out, Pty, sh};
use std::fs::File;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};

/// Runs a script that ends with `exit`, and hides the original's prompts, so
/// that a test sees its own bug and not the prompts or the endless loop.
fn run(script: impl AsRef<[u8]>) -> Out {
    let mut out = sh([script.as_ref(), b"\nexit\n"].concat());
    out.stdout = out.stdout.replace("$ ", "");
    out
}

/// Fails unless the script was refused before running anything.
fn assert_syntax_error(script: &str) {
    let out = sh(script);
    assert!(out.stderr.contains("syntax error"), "{script}");
    assert_eq!((out.stdout.as_str(), out.status), ("", 2), "{script}");
}

#[test]
fn end_of_input_ends_the_shell() {
    // Was an endless loop of prompts, ended here by closing its output.
    assert_eq!(sh("true\n").status, 0);
}

#[test]
fn no_prompt_without_a_terminal() {
    assert_eq!(sh("exit\n").stdout, "");
}

#[test]
fn leading_pipe_is_a_syntax_error() {
    assert_syntax_error("| ls\n"); // was a panic
}

#[test]
fn empty_stage_is_a_syntax_error() {
    assert_syntax_error("ls / | | head -n 1\nexit\n");
}

#[test]
fn trailing_pipe_is_a_syntax_error() {
    // No `exit` here: the next line would be the missing stage.
    assert_syntax_error("ls / |\n");
}

#[test]
fn unclosed_double_quote_is_a_syntax_error() {
    assert_syntax_error("echo \"a\nexit\n");
}

#[test]
fn unclosed_single_quote_is_a_syntax_error() {
    assert_syntax_error("echo 'a\nexit\n");
}

#[test]
fn nul_byte_in_a_pipeline_is_a_syntax_error() {
    assert_syntax_error("printf a\0b | cat\nexit\n"); // was a panic in the child
}

#[test]
fn type_without_arguments_in_a_pipeline() {
    let out = run("type | cat\nprintf alive"); // was a panic
    assert_eq!(out.stdout, "alive");
}

#[test]
fn first_builtin_writes_to_the_pipe() {
    assert_eq!(run("echo hi | tr a-z A-Z").stdout, "HI\n");
}

#[test]
fn last_builtin_runs_in_a_pipeline() {
    // `type` was looked up as a program, and its absence was not reported.
    assert_eq!(run("ls / | type exit").stdout, "exit is a shell builtin\n");
}

#[test]
fn exit_in_a_pipeline_leaves_only_its_stage() {
    assert_eq!(run("exit 3 | cat\nprintf alive").stdout, "alive");
}

#[test]
fn unknown_last_command_is_reported() {
    let out = run("ls / | nosuchcmd");
    assert!(out.stderr.contains("nosuchcmd: command not found"));
    assert_eq!(out.status, 127);
}

#[test]
fn unknown_first_command_does_not_stop_the_others() {
    assert_eq!(run("nosuchcmd | wc -l").stdout.trim(), "0");
}

#[test]
fn errors_go_to_stderr() {
    let out = run("nosuchcmd\ntype nosuchcmd");
    assert_eq!(out.stdout, "");
    assert_eq!(out.stderr.lines().count(), 2, "{}", out.stderr);
}

#[test]
fn a_file_that_cannot_run_is_not_reported_as_missing() {
    let out = run("/etc/passwd");
    assert!(out.stderr.contains("/etc/passwd: Permission denied"));
    assert_eq!(out.status, 126);
}

#[test]
fn a_script_without_an_interpreter_line_runs() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("script");
    std::fs::write(&path, "echo \"ran with $1\"\n").unwrap();
    std::fs::set_permissions(&path, PermissionsExt::from_mode(0o755)).unwrap();
    let out = run(format!("{} arg", path.display()));
    assert_eq!(out.stdout, "ran with arg\n", "{}", out.stderr);
}

#[test]
fn type_describes_every_argument() {
    assert_eq!(run("type sh cat").stdout.lines().count(), 2);
}

#[test]
fn echo_prints_no_trailing_space() {
    assert_eq!(run("echo a 'b c'").stdout, "a b c\n");
}

#[test]
fn backslash_escapes() {
    let out = run(r#"printf '%s,' a\ b \| "c\"d""#);
    assert_eq!(out.stdout, r#"a b,|,c"d,"#);
}

#[test]
fn only_ascii_blanks_separate_words() {
    // A no-break space is part of the word, as in every other shell.
    assert_eq!(run("printf '[%s]' a\u{a0}b").stdout, "[a\u{a0}b]");
}

#[test]
fn invalid_utf8_is_passed_through() {
    // Was a panic. The test helper decodes the byte as U+FFFD.
    assert_eq!(run(b"printf '[%s]' \xff").stdout, "[\u{fffd}]");
}

#[test]
fn commands_read_what_follows_them_in_the_input() {
    // The original read ahead and then tried to run `data` itself.
    // `run` adds the `exit`, which is data for `cat` as well.
    assert_eq!(run("cat\ndata").stdout, "data\nexit\n");
}

#[test]
fn exit_uses_its_argument() {
    assert_eq!(sh("exit 7\n").status, 7);
}

#[test]
fn exit_without_argument_uses_the_last_status() {
    assert_eq!(run("sh -c 'exit 5'").status, 5);
}

#[test]
fn a_pipeline_has_the_status_of_its_last_stage() {
    assert_eq!(run("true | sh -c 'exit 5'").status, 5);
}

#[test]
fn death_by_signal_is_a_failure() {
    assert_eq!(run("sh -c 'kill -TERM $$'").status, 128 + 15);
}

#[test]
fn pipeline_stages_do_not_ignore_sigpipe() {
    // `yes` inherited the Rust runtime's ignored SIGPIPE, so instead of ending
    // quietly it complained about a write error.
    let out = run("yes | head -n 1");
    assert_eq!((out.stdout.as_str(), out.stderr.as_str()), ("y\n", ""));
}

#[test]
fn a_failed_write_is_not_fatal() {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("script");
    std::fs::write(&script, "echo hi\nexit 3\n").unwrap();
    let out = Command::new(common::shell())
        .stdin(File::open(script).unwrap())
        .stdout(writer)
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}"); // was a panic
}

#[test]
fn ctrl_c_ends_the_command_and_not_the_shell() {
    let mut p = Pty::start();
    // The quotes keep the echo of the typed line from matching `ready`.
    p.line("sh -c 'echo rea\"\"dy; exec sleep 30'");
    p.expect("ready");
    p.send("\x03");
    p.expect("$ ");
    p.line("echo ali''ve");
    p.expect("alive");
}

#[test]
fn ctrl_c_at_the_prompt_does_not_end_the_shell() {
    let mut p = Pty::start();
    p.send("\x03");
    p.expect("$ ");
    p.line("echo ali''ve");
    p.expect("alive");
}
