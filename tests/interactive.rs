//! Signals, job control and line editing, tested on a real pseudo-terminal.
//!
//! Keys are only pressed once `ps` shows that the program meant to receive them
//! is running in the foreground, so the tests do not depend on timing.

mod common;
use common::{Pty, eventually, is_alive, processes, shell};
use std::os::unix::fs::PermissionsExt;

const CTRL_C: &str = "\x03";
const CTRL_D: &str = "\x04";
const CTRL_Z: &str = "\x1a";
const CTRL_BACKSLASH: &str = "\x1c";
const UP: &str = "\x1b[A";

/// Presses Ctrl-Z and returns what the shell says about it.
fn suspend(p: &mut Pty) -> String {
    p.send(CTRL_Z);
    p.expect("^Z");
    p.expect("\r\n");
    let line = p.expect("\r\n");
    p.expect("$ ");
    line
}

/// Presses Ctrl-C and waits for the prompt.
fn interrupt(p: &mut Pty) -> String {
    p.send(CTRL_C);
    p.expect("^C");
    p.expect("$ ")
}

fn has_program(name: &str) -> bool {
    let found = common::sh(format!("type {name}")).status == 0;
    if !found {
        eprintln!("skipped: no {name}");
    }
    found
}

fn kill(pid: i32, signal: i32) {
    // SAFETY: `kill` has no memory-safety preconditions.
    assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
}

fn numbers(range: std::ops::RangeInclusive<u32>) -> String {
    range.map(|n| format!("{n}\n")).collect()
}

// Ctrl-C and Ctrl-\

#[test]
fn ctrl_c_ends_a_command_or_pipeline_and_abandons_the_line() {
    let mut p = Pty::start();
    for (line, commands) in [
        ("sleep 30", &["sleep 30"][..]),
        ("sleep 30 | sleep 31", &["sleep 30", "sleep 31"]),
        ("sleep 30; echo n\"\"o", &["sleep 30"]),
        ("sleep 30 && echo n\"\"o", &["sleep 30"]),
        (
            "sleep 30 | sleep 31; echo n\"\"o",
            &["sleep 30", "sleep 31"],
        ),
    ] {
        let running = p.start_job(line, commands);
        let out = interrupt(&mut p);
        assert!(!out.contains("no"), "{line}: {out}");
        assert_eq!(p.run("echo $?"), "130\n<0>", "{line}");
        assert!(running.iter().all(|r| !is_alive(r.pid)), "{line}");
    }
}

#[test]
fn ctrl_c_abandons_the_right_side_of_or() {
    let mut p = Pty::start();
    p.start_job("sleep 30 || echo n\"\"o", &["sleep 30"]);
    let out = interrupt(&mut p);
    assert!(!out.contains("no"), "{out}");
}

#[test]
fn ctrl_c_abandons_the_line_after_a_negated_pipeline() {
    let mut p = Pty::start();
    p.start_job("! sleep 30; echo n\"\"o", &["sleep 30"]);
    let out = interrupt(&mut p);
    assert!(!out.contains("no"), "{out}");
}

#[test]
fn a_command_that_exits_with_130_was_not_interrupted() {
    let mut p = Pty::start();
    p.line("sh -c 'exit 130'; echo ye\"\"s");
    assert!(p.expect("$ ").contains("yes"));
}

#[test]
fn a_command_that_handles_ctrl_c_does_not_end_the_line() {
    let mut p = Pty::start();
    let line = "sh -c 'trap \"exit 3\" INT; sleep 30; :'; echo status-$?";
    p.start_job(line, &["sleep 30"]);
    assert!(interrupt(&mut p).contains("status-3"));
}

#[test]
fn ctrl_c_at_the_prompt_discards_the_line() {
    let mut p = Pty::start();
    p.send("echo ju\"\"nk");
    p.send(CTRL_C);
    assert!(!p.expect("$ ").contains("junk"));
    assert_eq!(p.run("echo $?"), "130\n<0>");

    p.line("echo 'ju");
    p.expect("> ");
    p.send(CTRL_C);
    p.expect("$ ");
    assert_eq!(p.run("echo $?"), "130\n<0>");
}

#[test]
fn ctrl_c_interrupts_the_wait_builtin() {
    let mut p = Pty::start();
    p.line("sleep 30 &");
    p.expect("$ ");
    p.line("echo rea\"\"dy; wait; echo n\"\"o");
    p.expect("ready");
    // `ready` comes just before the shell goes to sleep in the wait.
    eventually("the shell to wait", || {
        let me = p.pid();
        p.foreground()
            .iter()
            .any(|r| r.pid == me && r.stat.starts_with('S'))
    });
    assert!(!interrupt(&mut p).contains("no"));
    assert_eq!(p.run("echo $?"), "130\n<0>");
    assert!(p.run("jobs").contains("Running    sleep 30 &"));
}

#[test]
fn ctrl_backslash_kills_the_command_and_not_the_shell() {
    let mut p = Pty::start();
    p.start_job("sleep 30", &["sleep 30"]);
    p.send(CTRL_BACKSLASH);
    p.expect("sleep 30: killed by SIGQUIT");
    p.expect("$ ");
    assert_eq!(p.run("echo $?"), "131\n<0>");
}

#[test]
fn ctrl_z_and_ctrl_backslash_at_the_prompt_do_no_harm() {
    let mut p = Pty::start();
    p.send("echo ali");
    p.send(CTRL_Z);
    p.expect("$ "); // the line is drawn again
    p.line("\"\"ve");
    p.expect("alive");
    p.expect("$ ");
    p.send(CTRL_BACKSLASH);
    p.expect("$ ");
    assert_eq!(p.run("echo alive"), "alive\n<0>");
}

#[test]
fn ctrl_c_ends_a_sourced_file_and_the_line() {
    let mut p = Pty::start();
    let file = p.home.path().join("file");
    std::fs::write(file, "sleep 30\necho n\"\"o\n").unwrap();
    p.start_job(". ./file; echo n\"\"o", &["sleep 30"]);
    let out = interrupt(&mut p);
    assert!(!out.contains("no"), "{out}");
    assert_eq!(p.run("echo $?"), "130\n<0>");
}

/// Its lines must not run as commands of their own.
#[test]
fn an_expansion_of_several_lines_is_refused_as_a_whole() {
    let mut p = Pty::start();
    p.line("echo ${x:-");
    p.expect("> ");
    p.line("${HOME} echo n\"\"o");
    p.expect("> ");
    p.line("echo n\"\"o");
    p.expect("> ");
    p.line("}");
    p.expect("only `${name}` is supported");
    let out = p.expect("$ ");
    assert!(!out.contains("no"), "{out}");
}

/// A script stops there, but at a prompt the user can go on.
#[test]
fn an_error_in_a_sourced_file_does_not_end_the_shell() {
    let mut p = Pty::start();
    let file = p.home.path().join("file");
    std::fs::write(file, "echo in\nset -e\necho n\"\"o\n").unwrap();
    // The rest of the line may rely on what was refused, so it does not run.
    for (line, message) in [
        (". ./file", "in\r\npitot: syntax error: the builtin `set`"),
        ("set -e", "the builtin `set` is not supported"),
        ("x=set; $x -e", "the builtin `set` is not supported"),
        (
            "eval 'set -e' || true",
            "the builtin `set` is not supported",
        ),
        (". ./nosuch", "./nosuch: No such file or directory"),
        ("umask zz", "umask: zz: not an octal mask"),
        ("! umask zz", "umask: zz: not an octal mask"),
    ] {
        p.line(&format!("{line}; echo n\"\"o"));
        p.expect("\r\n"); // the end of the echoed line
        let out = p.expect("$ ");
        assert!(
            out.contains(message) && !out.contains("no\r"),
            "{line}: {out}"
        );
        assert_eq!(p.run("echo $?"), "2\n<0>", "{line}");
    }
    assert_eq!(
        p.run("eval 'exit_status=3; sh -c \"exit $exit_status\"'"),
        "<3>"
    );
    p.line("eval 'exit 6'");
    assert_eq!(p.wait_exit(), 6);
}

// Stopping and continuing jobs

#[test]
fn ctrl_z_then_bg_then_fg() {
    let mut p = Pty::start();
    for (line, commands) in [
        ("sleep 30", &["sleep 30"][..]),
        ("sleep 30 | sleep 31", &["sleep 30", "sleep 31"]),
    ] {
        let running = p.start_job(line, commands);
        let stopped = format!("[1]+ Stopped    {line}");
        assert_eq!(suspend(&mut p), stopped);
        assert_eq!(p.run("echo $?"), format!("{}\n<0>", 128 + libc::SIGTSTP));
        assert_eq!(p.run("jobs"), format!("{stopped}\n<0>"));
        let stat = |pid| processes().into_iter().find(|r| r.pid == pid).unwrap().stat;
        assert!(running.iter().all(|r| stat(r.pid).starts_with('T')));

        assert_eq!(p.run("bg"), format!("[1] {line} &\n<0>"));
        assert_eq!(p.run("jobs"), format!("[1]+ Running    {line} &\n<0>"));
        assert!(running.iter().all(|r| !stat(r.pid).starts_with('T')));

        p.start_job("fg", commands);
        interrupt(&mut p);
        assert_eq!(p.run("jobs"), "<0>", "{line}");
    }
}

#[test]
fn a_stopped_job_finishes_in_the_background_and_is_reported_once() {
    let mut p = Pty::start();
    for (exit, report) in [("0", "Done"), ("3", "Done(3)")] {
        p.line(&format!(
            "sh -c 'kill -STOP $$; echo fin\"\"ished; exit {exit}'"
        ));
        p.expect("Stopped");
        p.expect("$ ");
        p.line("bg");
        let mut out = p.expect("$ ");
        eventually("the report", || {
            out += &p.enter();
            out.contains("Done")
        });
        out += &(p.enter() + &p.enter());
        assert!(out.contains("finished"), "{out}");
        assert!(out.contains(&format!("[1]+ {report:<10} sh -c")), "{out}");
        assert_eq!(out.matches("Done").count(), 1, "{out}");
        assert_eq!(p.run("jobs"), "<0>");
    }
}

#[test]
fn a_background_job_that_is_killed_is_reported() {
    let mut p = Pty::start();
    p.line("sleep 30 &");
    p.expect("$ ");
    kill(p.children()[0].pid, libc::SIGKILL);
    let mut out = String::new();
    eventually("the report", || {
        out = p.enter();
        out.contains("sleep 30")
    });
    assert!(out.contains("[1]+ SIGKILL    sleep 30"), "{out}");
}

#[test]
fn several_jobs_and_the_ways_to_name_them() {
    let mut p = Pty::start();
    // Not `cat`: on macOS a read from the terminal that is stopped and continued
    // fails with EINTR, in every shell.
    p.start_job("tail -f /dev/null", &["tail -f /dev/null"]);
    suspend(&mut p);
    p.line("sleep 31 &");
    p.expect("[2] ");
    p.expect("$ ");
    p.start_job("sleep 32", &["sleep 32"]);
    assert_eq!(suspend(&mut p), "[3]+ Stopped    sleep 32");
    let table = "[1]- Stopped    tail -f /dev/null\n[2]  Running    sleep 31 &\n[3]+ Stopped    sleep 32\n<0>";
    assert_eq!(p.run("jobs"), table);

    assert_eq!(p.run("fg %sleep"), "pitot: fg: %sleep: ambiguous job\n<1>");
    assert_eq!(p.run("fg %9"), "pitot: fg: %9: no such job\n<1>");

    // Each spec must bring back the right job. Stopping it again makes it the
    // current one.
    for (spec, command) in [
        ("%-", "tail -f /dev/null"),
        ("%2", "sleep 31"),
        ("%t", "tail -f /dev/null"),
        ("%-", "sleep 31"),
    ] {
        p.start_job(&format!("fg {spec}"), &[command]);
        assert!(suspend(&mut p).contains(command), "{spec}");
    }
    p.start_job("fg %+", &["sleep 31"]);
    interrupt(&mut p);
    assert_eq!(
        p.run("jobs"),
        "[1]+ Stopped    tail -f /dev/null\n[3]- Stopped    sleep 32\n<0>"
    );
    // The lowest free number is used again.
    p.line("sleep 33 &");
    p.expect("[2] ");
}

#[test]
fn a_background_job_that_reads_the_terminal_stops_until_fg() {
    let mut p = Pty::start();
    p.line("sh -c 'read x; echo \"got:$x\"' &");
    p.expect("$ ");
    eventually("the job to stop", || p.run("jobs").contains("[1]+ Stopped"));
    p.line("fg");
    p.expect("got:$x\"'\r\n"); // the job's text
    p.line("hello");
    p.expect("got:hello");
    p.expect("$ ");
    assert_eq!(p.run("jobs"), "<0>");
}

#[test]
fn each_job_is_a_process_group_and_gets_the_terminal_in_the_foreground() {
    let mut p = Pty::start();
    let me = p.pid();
    let commands = ["sleep 30", "sleep 31", "sleep 32"];
    let job = p.start_job("sleep 30 | sleep 31 | sleep 32", &commands);
    for r in &job {
        assert_eq!((r.pgid, r.tpgid), (job[0].pid, job[0].pid), "{r:?}");
    }
    suspend(&mut p);
    assert_eq!(p.foreground()[0].pgid, me);

    p.line("sleep 33 | sleep 34 &");
    p.expect("$ ");
    let mut background = Vec::new();
    eventually("the background job", || {
        background = p.children();
        background.retain(|r| ["sleep 33", "sleep 34"].contains(&r.command.as_str()));
        background.len() == 2
    });
    for r in &background {
        assert_eq!(r.pgid, background[0].pgid);
        assert!(![me, job[0].pgid].contains(&r.pgid), "{r:?}");
        assert_eq!(r.tpgid, me);
    }

    let again = p.start_job("fg %1", &commands);
    assert_eq!(again[0].tpgid, job[0].pid);
    interrupt(&mut p);
    assert_eq!(p.foreground()[0].pgid, me);
}

#[test]
fn a_shell_inside_the_shell_has_its_own_jobs() {
    let mut p = Pty::start();
    p.line(shell().to_str().unwrap());
    p.expect("\r\n");
    p.expect("$ ");
    p.start_job("sleep 30", &["sleep 30"]);
    suspend(&mut p);
    p.start_job("fg", &["sleep 30"]);
    interrupt(&mut p);
    p.send(CTRL_D);
    p.expect("$ ");
    eventually("the outer shell to be alone", || p.children().is_empty());
    assert_eq!(p.run("jobs"), "<0>");
}

#[test]
fn a_stopped_job_that_was_killed_does_not_hold_up_exit() {
    let mut p = Pty::start();
    let job = p.start_job("sleep 30", &["sleep 30"]);
    suspend(&mut p);
    kill(job[0].pid, libc::SIGKILL);
    eventually("the job to end", || !is_alive(job[0].pid));
    p.line("exit 7");
    assert_eq!(p.wait_exit(), 7);
}

#[test]
fn kill_ends_a_stopped_job() {
    let mut p = Pty::start();
    let job = p.start_job("sleep 30 | sleep 31", &["sleep 30", "sleep 31"]);
    suspend(&mut p);
    assert_eq!(p.run("kill %1"), "<0>");
    eventually("the job to end", || job.iter().all(|r| !is_alive(r.pid)));
}

// Terminal settings

/// Whether the terminal is as a command expects it: line by line, with echo.
fn is_cooked(p: &mut Pty) -> bool {
    let modes = p.run("stty -a");
    let has = |mode| modes.split_whitespace().any(|w| w == mode);
    has("icanon") && has("echo")
}

#[test]
fn raw_mode_ends_with_a_program_that_is_killed_or_stopped() {
    let mut p = Pty::start();
    assert!(is_cooked(&mut p));
    p.line("sh -c 'stty raw -echo; kill -KILL $$'");
    p.expect("killed by SIGKILL");
    p.expect("$ ");
    assert!(is_cooked(&mut p));

    p.line("sh -c 'stty raw -echo; kill -STOP $$; stty -a; stty sane; echo en\"\"d'");
    p.expect("Stopped");
    p.expect("$ ");
    assert!(is_cooked(&mut p));
    p.line("fg"); // the program gets its own settings back
    let modes = p.expect("end");
    assert!(
        modes.contains("-icanon") && modes.contains("-echo "),
        "{modes}"
    );
    p.expect("$ ");
    assert!(is_cooked(&mut p));
}

#[test]
fn raw_mode_comes_back_after_a_stop_in_the_background() {
    let mut p = Pty::start();
    p.line("sh -c 'stty raw -echo; kill -STOP $$; read x; stty -a; stty sane; echo en\"\"d'");
    p.expect("Stopped");
    p.expect("$ ");
    p.run("bg"); // where reading the terminal stops it again
    eventually("the job to stop", || p.run("jobs").contains("[1]+ Stopped"));
    p.line("fg");
    p.expect("en\"\"d'\r\n"); // the job's text
    p.send("x\n");
    let modes = p.expect("end");
    assert!(modes.contains("-icanon"), "{modes}");
}

#[test]
fn settings_made_by_a_command_that_exits_persist() {
    let mut p = Pty::start();
    assert_eq!(p.run("stty -echo"), "<0>");
    assert!(p.run("stty -a").contains(" -echo "));
    // They are also what is restored after a program that is killed.
    p.line("sh -c 'stty echo; kill -KILL $$'");
    p.expect("killed by SIGKILL");
    p.expect("$ ");
    assert!(p.run("stty -a").contains(" -echo "));
    p.run("stty echo");
    assert!(is_cooked(&mut p));
}

#[test]
fn a_full_screen_program_can_be_stopped_and_continued() {
    if !has_program("less") {
        return;
    }
    let mut p = Pty::start();
    let text: String = (1..=200).map(|n| format!("row {n}.\n")).collect();
    std::fs::write(p.home.path().join("text"), text).unwrap();
    p.line("LESS= less text");
    p.expect("row 49.");
    p.expect("text"); // its prompt
    // A signal that comes before `less` waits for a key can get lost in it.
    eventually("less to wait", || {
        p.foreground().iter().all(|r| r.stat.starts_with('S'))
    });
    p.send(CTRL_Z);
    p.expect("Stopped");
    p.expect("$ ");
    assert!(is_cooked(&mut p));
    p.line("fg");
    p.expect("row 49.");
    p.send("G");
    p.expect("row 200.");
    p.send("q");
    p.expect("$ ");
    assert_eq!(p.run("echo $?"), "0\n<0>");
    assert!(is_cooked(&mut p));
}

/// The terminal's file description is shared, so a program can leave it
/// non-blocking. A shell must not take the resulting EAGAIN for end of input.
#[test]
fn a_program_that_leaves_the_terminal_nonblocking_does_not_end_the_shell() {
    if !has_program("perl") {
        return;
    }
    let mut p = Pty::start();
    p.line("perl -MFcntl -e 'fcntl(STDIN, F_SETFL, O_RDWR | O_NONBLOCK) or die'");
    p.expect("$ ");
    p.line("echo ali\"\"ve");
    p.expect("alive");
}

/// The prompt must not end up in the log, and must be there at all.
#[test]
fn an_interactive_shell_with_its_output_in_a_pipe() {
    let mut p = Pty::start();
    p.line(&format!("{} | cat > log", shell().display()));
    p.expect("\r\n");
    p.expect("$ ");
    p.line("echo lo\"\"gged");
    p.expect("$ ");
    p.start_job("sleep 30", &["sleep 30"]);
    interrupt(&mut p);
    p.line("exit");
    p.expect("$ ");
    let log = |p: &Pty| std::fs::read_to_string(p.home.path().join("log")).unwrap();
    assert_eq!(log(&p), "logged\n");
    // On a terminal like this the line editor can only write to the output.
    p.line(&format!("TERM=dumb {} | cat > log", shell().display()));
    p.await_foreground(&["cat"]); // or the outer shell would get the next line
    p.line("echo lo\"\"gged");
    p.line("exit");
    p.expect("exit\r\n");
    p.expect("$ ");
    assert_eq!(log(&p), "logged\n");
}

// Leaving the shell

#[test]
fn leaving_with_stopped_jobs_needs_a_second_try() {
    for key in ["exit 7\r", CTRL_D] {
        let mut p = Pty::start();
        let job = p.start_job("sleep 30", &["sleep 30"]);
        suspend(&mut p);
        let refuse = |p: &mut Pty| {
            p.send(key);
            p.expect("there are stopped jobs");
            p.expect("$ ");
        };
        refuse(&mut p);
        p.run(":"); // any other command makes the warning due again
        refuse(&mut p);
        p.send(key);
        let status = p.wait_exit();
        assert!(key == CTRL_D || status == 7, "{status}");
        // The kernel hangs up stopped jobs that nobody can continue.
        eventually("the job to end", || !is_alive(job[0].pid));
    }
}

#[test]
fn ctrl_d_ends_the_shell_but_only_from_an_empty_command() {
    let mut p = Pty::start();
    p.line("echo 'a");
    p.expect("> ");
    p.send(CTRL_D);
    p.expect("syntax error: unclosed single quote");
    p.expect("$ ");
    assert_eq!(p.run("echo $?"), "2\n<0>");
    p.line("sh -c 'exit 4'");
    p.expect("$ ");
    p.send(CTRL_D);
    assert_eq!(p.wait_exit(), 4);
}

#[test]
fn closing_the_terminal_ends_the_shell() {
    let mut p = Pty::start();
    p.hang_up();
    p.wait_exit();

    let mut p = Pty::start();
    let job = p.start_job("sleep 30 | sleep 31", &["sleep 30", "sleep 31"]);
    p.hang_up();
    p.wait_exit();
    eventually("the job to end", || job.iter().all(|r| !is_alive(r.pid)));
}

// Editing, history and completion

#[test]
fn an_unclosed_quote_continues_on_the_next_line() {
    let mut p = Pty::start();
    p.line("echo 'one");
    p.expect("> ");
    p.line("two' three");
    p.expect("\r\n");
    assert_eq!(p.expect("$ ").matches("one\r\ntwo three\r\n").count(), 1);
}

#[test]
fn a_comment_that_ends_in_a_backslash_is_not_continued() {
    let mut p = Pty::start();
    p.line("echo a # note \\");
    p.expect("\r\n"); // the end of the echoed line
    let out = p.expect("$ ");
    assert!(out.contains("a\r\n") && !out.contains("> "), "{out}");
}

/// Input typed while a command runs waits for the shell.
#[test]
fn lines_typed_ahead_all_run() {
    let mut p = Pty::start();
    p.start_job("sleep 1", &["sleep 1"]);
    p.send("echo fi\"\"rst\recho sec\"\"ond\r");
    p.expect("first");
    p.expect("second");
}

#[test]
fn history_is_kept_between_shells() {
    let mut p = Pty::start();
    p.line("echo o\"\"ne");
    p.expect("one");
    p.expect("$ ");
    p.send(UP);
    p.send("\r");
    p.expect("one");
    p.expect("$ ");
    p.line("  echo sec\"\"ret | cat");
    p.expect("secret");
    p.expect("$ ");
    let flight = p.run(" flight");
    assert!(flight.contains("no pipeline has been recorded"), "{flight}");
    p.line("history");
    p.expect("\r\n");
    let shown = p.expect("$ ");
    assert!(shown.contains("    1  echo o\"\"ne\r\n"), "{shown}");
    assert!(!shown.contains("sec"), "{shown}");
    p.send(CTRL_D);
    p.wait_exit();

    let file = p.home.path().join(".local/state/pitot/history");
    let mode = std::fs::metadata(&file).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let saved = std::fs::read_to_string(&file).unwrap();
    assert!(
        saved.contains("echo o\"\"ne\n") && !saved.contains("sec"),
        "{saved}"
    );

    let home = std::mem::replace(&mut p.home, tempfile::tempdir().unwrap());
    let mut p = Pty::start_in(home, &[]);
    p.send(UP); // history
    p.send(UP); // echo
    p.send("\r");
    p.expect("one");
    p.expect("$ ");
    assert!(p.run("history").contains("    1  echo o\"\"ne\n"));
}

#[test]
fn where_the_history_is() {
    let history = |home: &std::path::Path, name: &str| {
        let text = std::fs::read_to_string(home.join(name));
        text.unwrap_or_default().contains(": marker")
    };
    let run = |env: &[(&str, &str)], old_file: bool| {
        let home = tempfile::tempdir().unwrap();
        if old_file {
            std::fs::write(home.path().join(".pitot_history"), "#V2\n").unwrap();
        }
        let xdg = home.path().join("xdg").display().to_string();
        let env: Vec<_> = env
            .iter()
            .map(|(k, v)| (*k, v.replace("XDG", &xdg)))
            .collect();
        let env: Vec<_> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let mut p = Pty::start_in(home, &env);
        p.run(": marker");
        std::mem::replace(&mut p.home, tempfile::tempdir().unwrap())
    };
    let default = run(&[("XDG_STATE_HOME", "")], false);
    assert!(history(default.path(), ".local/state/pitot/history"));
    assert!(!default.path().join(".pitot_history").exists());
    let xdg = run(&[("XDG_STATE_HOME", "XDG")], false);
    assert!(history(xdg.path(), "xdg/pitot/history"));
    let mode = std::fs::metadata(xdg.path().join("xdg/pitot"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o700);
    let old = run(&[("XDG_STATE_HOME", "XDG")], true);
    assert!(history(old.path(), ".pitot_history"));
}

#[test]
fn an_empty_name_turns_the_history_file_off() {
    let mut p = Pty::start_in(tempfile::tempdir().unwrap(), &[("PITOT_HISTORY", "")]);
    p.run(": marker");
    assert!(p.run("history").contains(": marker"));
    assert_eq!(std::fs::read_dir(p.home.path()).unwrap().count(), 0);
}

#[test]
fn a_history_that_cannot_be_saved_is_reported() {
    let home = tempfile::tempdir().unwrap();
    let file = home.path().join("missing/history");
    let mut p = Pty::start_with(home, &[("PITOT_HISTORY", file.to_str().unwrap())]);
    let out = p.expect("$ ");
    let message = "history: No such file or directory";
    assert!(
        out.contains("the history is not saved: ") && out.contains(message),
        "{out}"
    );
}

/// It used to stop saving without a word.
#[test]
fn an_unreadable_history_file_is_reported_and_kept() {
    let home = tempfile::tempdir().unwrap();
    let file = home.path().join("history");
    let bytes = b"#V2\necho caf\xe9\n";
    std::fs::write(&file, bytes).unwrap();
    let mut p = Pty::start_with(home, &[("PITOT_HISTORY", file.to_str().unwrap())]);
    assert!(p.expect("$ ").contains("the history is not saved: "));
    p.run(":");
    assert_eq!(std::fs::read(&file).unwrap(), bytes);
}

#[test]
fn no_line_of_a_private_command_is_saved() {
    let mut p = Pty::start();
    p.line(" echo 'a");
    p.expect("> ");
    p.line("secret'");
    p.expect("$ ");
    assert!(!p.run(" history").contains("secret"));
    let saved = std::fs::read_to_string(p.home.path().join(".local/state/pitot/history"));
    assert!(!saved.unwrap_or_default().contains("secret"));
}

/// Ctrl-D ends the command, which then runs like any other.
#[test]
fn a_command_ended_by_ctrl_d() {
    let mut p = Pty::start();
    p.run("echo first | cat");
    p.line(" echo sec\"\"ret | cat \\");
    p.expect("> ");
    p.send(CTRL_D);
    p.expect("secret");
    p.expect("$ ");
    let report = p.run("flight");
    assert!(
        report.contains("echo first") && !report.contains("sec"),
        "{report}"
    );

    // An earlier Ctrl-C has nothing to do with it.
    p.start_job("sleep 30", &["sleep 30"]);
    interrupt(&mut p);
    p.line("echo o\"\"ne; echo tw\"\"o \\");
    p.expect("> ");
    p.send(CTRL_D);
    p.expect("one");
    p.expect("two");
}

#[test]
fn two_shells_can_share_a_history_file() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("history");
    let start = || {
        let env = [("PITOT_HISTORY", file.to_str().unwrap())];
        Pty::start_in(tempfile::tempdir().unwrap(), &env)
    };
    let (mut a, mut b) = (start(), start());
    a.run(": a1");
    b.run(": b1");
    a.run(": a2");
    let saved = std::fs::read_to_string(&file).unwrap();
    for line in [": a1", ": b1", ": a2"] {
        assert_eq!(saved.matches(line).count(), 1, "{line} in {saved}");
    }
}

#[test]
fn tab_completes_commands_and_file_names() {
    let home = tempfile::tempdir().unwrap();
    let bin = home.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let tool = bin.join("zz-tool");
    std::fs::write(&tool, "echo tool-ran\n").unwrap();
    std::fs::set_permissions(&tool, PermissionsExt::from_mode(0o755)).unwrap();
    for name in ["plain", "with space"] {
        std::fs::write(home.path().join(name), format!("inside {name}\n")).unwrap();
    }
    let path = format!("{}:/usr/bin:/bin", bin.display());
    let mut p = Pty::start_in(home, &[("PATH", &path)]);
    for (typed, output) in [
        ("zz-t\t", "tool-ran"),
        ("cat pl\t", "inside plain"),
        ("cat wi\t", "inside with space"),
        ("cat with\\ s\t", "inside with space"),
        ("cat <wi\t", "inside with space"),
    ] {
        p.line(typed);
        p.expect(output);
        p.expect("$ ");
    }
}

/// The name browsers give to a second download.
#[test]
fn tab_escapes_every_special_character() {
    let mut p = Pty::start();
    std::fs::write(p.home.path().join("file (1).txt"), "in\"\"side\n").unwrap();
    p.line("cat fi\t");
    let out = p.expect("$ ") + &p.expect("$ "); // completion redraws the prompt
    assert!(out.contains("in\"\"side"), "{out}");
}

// Collecting children

#[test]
fn many_short_commands_get_the_right_status() {
    let mut p = Pty::start();
    for i in 0..50 {
        assert_eq!(p.run("true"), "<0>", "round {i}");
        assert_eq!(p.run("false | true"), "<0>", "round {i}");
        assert_eq!(p.run("true | false"), "<1>", "round {i}");
        assert_eq!(
            p.run(&format!("echo {i} | sh -c 'cat; exit {i}'")),
            format!("{i}\n<{i}>")
        );
    }
    // The same without a prompt in between, and with background jobs ending
    // while others run in the foreground.
    let line = format!(
        "{}echo e\"\"nd",
        "true & false | true; false & true; ".repeat(12)
    );
    p.line(&line);
    p.expect("end");
    p.expect("$ ");
    assert_eq!(p.run("sh -c 'exit 9'"), "<9>");
    eventually("the background jobs to be reported", || {
        p.enter();
        p.run("jobs") == "<0>"
    });
}

#[test]
fn no_zombies_are_left() {
    let mut p = Pty::start();
    p.run("true | true | true");
    p.line("true & true | true & sh -c 'true & true' &");
    p.expect("$ ");
    p.start_job("sleep 30 | sleep 31", &["sleep 30", "sleep 31"]);
    suspend(&mut p);
    p.start_job("fg %sleep", &["sleep 30", "sleep 31"]);
    interrupt(&mut p);
    eventually("all children to be gone", || {
        p.enter();
        p.children().is_empty()
    });
}

// The flight recorder, which is on in an interactive shell

#[test]
fn a_recording_interrupted_by_ctrl_c_keeps_what_arrived() {
    let mut p = Pty::start();
    p.start_job("yes | sleep 30", &["yes", "sleep 30"]);
    interrupt(&mut p);
    let report = p.run("flight");
    assert!(
        report.contains(" 1  SIGINT ") && report.contains(" 2  SIGINT "),
        "{report}"
    );
    assert!(p.run("peek 1 > kept").ends_with("<1>")); // incomplete
    let kept = std::fs::read_to_string(p.home.path().join("kept")).unwrap();
    assert!(kept.starts_with("y\ny\n"));
    p.start_job("sleep 30 | sleep 31", &["sleep 30", "sleep 31"]);
    interrupt(&mut p);
    assert!(p.run("flight").contains("sleep 31")); // the next one is recorded
}

/// Both stop the pipeline while much of the data is still on its way.
#[test]
fn a_recorded_pipeline_loses_nothing_when_stopped_and_continued() {
    let mut p = Pty::start();
    let all = numbers(1..=200_000);

    // The last stage stops the whole group, once data has reached it.
    p.line("seq 1 200000 | cat | sh -c 'read a; kill -TSTP 0; echo $a; cat' > out");
    p.expect("Stopped");
    p.expect("$ ");
    check_stopped_and_finish(&mut p, &all);

    // One stage stops itself, which leaves the others running until Ctrl-Z.
    p.line("seq 1 200000 | sh -c 'kill -STOP $$; cat' | cat > out");
    eventually("the stage to stop", || {
        p.foreground().iter().any(|r| r.stat.starts_with('T'))
    });
    suspend(&mut p);
    check_stopped_and_finish(&mut p, &all);
}

fn check_stopped_and_finish(p: &mut Pty, all: &str) {
    let report = p.run("flight");
    assert!(report.contains(" 3  stopped "), "{report}");
    assert!(p.run("peek 1 > early").ends_with("<1>")); // there is more to come
    p.line("fg");
    p.expect("$ ");
    assert_eq!(p.run("echo $?"), "0\n<0>");
    assert_eq!(p.run("jobs"), "<0>");
    let report = p.run("flight");
    assert!(
        !report.contains("stopped") && !report.contains("incomplete"),
        "{report}"
    );
    for command in ["peek 1 > one", "peek 2 > two"] {
        assert_eq!(p.run(command), "<0>");
    }
    for name in ["out", "one", "two"] {
        let got = std::fs::read_to_string(p.home.path().join(name)).unwrap();
        assert!(got == all, "{name}: {} bytes of {}", got.len(), all.len());
    }
}

/// Whoever started the shell may not have job control, and would then never take
/// the terminal back by itself.
#[test]
fn the_terminal_is_handed_back_on_exit() {
    let mut p = Pty::start();
    let inner = shell().display().to_string();
    p.line(&format!("sh -c '{inner}; read x; echo \"got <$x>\"'"));
    p.expect("\r\n");
    p.expect("$ ");
    p.line("exit");
    p.expect("\x1b[?2004l"); // the inner shell has stopped reading
    p.line("hello");
    p.expect("got <hello>");
    p.expect("$ ");
}

#[test]
fn a_byte_that_is_not_utf8_does_not_end_the_shell() {
    let mut p = Pty::start();
    p.send_bytes(b"echo \xff\r");
    p.expect("not valid UTF-8");
    p.expect("$ ");
    p.send("\x03"); // drop whatever is left of the line
    p.expect("$ ");
    assert_eq!(p.run("echo alive"), "alive\n<0>");
}

/// The time a job spends stopped is not any stage's fault.
#[test]
fn time_spent_stopped_is_not_counted() {
    let mut p = Pty::start();
    // Ctrl-Z, and not a stage that stops the group: that could come before the
    // others have joined it, or while a stage is starting its own child.
    p.start_job("sleep 1 | cat", &["sleep 1", "cat"]);
    suspend(&mut p);
    p.run("sleep 2");
    p.line("fg");
    p.expect("sleep 1 | cat\r\n");
    p.expect("$ ");
    let report = p.run("flight");
    for row in report.lines().skip(1).take(2) {
        let wall = row.split_whitespace().nth(2).unwrap();
        assert!(wall.ends_with("ms") || wall.starts_with("1."), "{report}");
    }
}
