//! End-to-end behaviour that the original shell did not have at all.

mod common;
use common::{Out, run_command, sh, shell};
use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::process::Command;

/// An empty directory to run the shell in.
struct Dir {
    _temp: tempfile::TempDir,
    /// With symlinks resolved, because macOS's temporary directory is one.
    path: PathBuf,
}

impl Dir {
    fn new() -> Dir {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().canonicalize().unwrap();
        Dir { _temp: temp, path }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(shell());
        cmd.args(args)
            .current_dir(&self.path)
            .env("PWD", &self.path)
            .env_remove("OLDPWD")
            .env_remove("PITOT_FLIGHT");
        cmd
    }

    fn run(&self, args: &[&str]) -> Out {
        run_command(self.command(args), b"")
    }

    fn write(&self, name: &str, text: &str) {
        fs::write(self.path.join(name), text).unwrap();
    }
}

fn c(script: &str) -> Out {
    Dir::new().run(&["-c", script])
}

/// Runs each script with `-c` in its own directory and compares its standard
/// output. All of them must end with status 0.
fn check(cases: &[(&str, &str)]) {
    for (script, stdout) in cases {
        let out = c(script);
        let got = (out.stdout.as_str(), out.status);
        assert_eq!(got, (*stdout, 0), "{script}\nstderr: {}", out.stderr);
    }
}

#[test]
fn redirections() {
    check(&[
        ("echo a >f; echo b >>f; cat <f", "a\nb\n"),
        ("echo long >f; echo s >|f; cat f", "s\n"),
        ("echo a >f >g; cat f; echo -; cat g", "-\na\n"), // both are created
        (">f <f x=1; echo $x; ls", "1\nf\n"),             // no command
        ("echo a | >f; ls", "f\n"),
        (">f echo 1 a2>g; cat f g", "1 a2\n"),
        ("x='a b'; echo hi >$x; cat 'a b'", "hi\n"), // the target is not split
        ("echo a | cat >f | cat; echo -; cat f", "-\na\n"),
        // Only the command is redirected, also if it is a builtin.
        ("echo a >f; echo b; cd . >g; ls >h", "b\n"),
    ]);
}

#[test]
fn duplicated_descriptors_are_applied_left_to_right() {
    check(&[
        ("sh -c 'echo o; echo e >&2' >f 2>&1; cat f", "o\ne\n"),
        (
            "sh -c 'echo o; echo e >&2' 2>&1 >f | sed 's/^/pipe:/'; cat f",
            "pipe:e\no\n",
        ),
        ("cd nosuch 2>&1 >f | grep -c nosuch; cat f", "1\n"),
        ("echo a 3>&1 >f >&3", "a\n"),
        ("sh -c 'echo a >&5' 5>f; cat f", "a\n"),
        ("echo a >f; cat 4<f <&4", "a\n"),
    ]);
}

#[test]
fn closed_descriptors() {
    check(&[
        ("echo a >&- 2>f; echo $?; grep -c 'write error' f", "1\n1\n"),
        ("echo a 3>f 3>&- >&3 || echo failed; cat f", "failed\n"),
    ]);
}

#[test]
fn failed_redirections() {
    for (redirection, message) in [
        ("<nosuch", "nosuch: No such file or directory"),
        (">nosuch/f", "nosuch/f: No such file or directory"),
        (">/", "/: "),
        ("<$nosuch", ": No such file or directory"),
        (">&9", "9: "),
        ("2>&x", "x: not a file descriptor"),
        (">f <nosuch", "nosuch: No such file or directory"),
    ] {
        // An external command, a builtin and no command at all.
        for cmd in ["cat", "echo ran", "x=ran"] {
            let script = format!("{cmd} {redirection}; echo $? [$x]");
            let out = c(&script);
            assert_eq!(out.stdout, "1 []\n", "{script}");
            assert!(out.stderr.contains(message), "{script}: {}", out.stderr);
        }
    }
}

#[test]
fn builtins_in_a_pipeline_run_in_a_subshell() {
    check(&[
        ("x=1; x=2 | cat; echo $x", "1\n"),
        ("export x=1 | cat; echo [$x]", "[]\n"),
        ("x=1; true | unset x; echo $x", "1\n"),
        (
            "a=$PWD; cd / | cat; cd . | cat; pwd >f; echo $a | cmp - f",
            "",
        ),
        ("exit 3 | cat; echo $?", "0\n"),
        ("true | exit 3; echo $?", "3\n"),
        ("false; echo $? | cat", "1\n"),
        ("echo a | echo b", "b\n"),
        ("cd /; pwd | cat", "/\n"),
        ("type cd nosuch 2>&1 | grep -c ''", "2\n"),
    ]);
}

#[test]
fn lists() {
    check(&[
        ("false && echo a || echo b", "b\n"),
        ("true || echo a && echo b", "b\n"), // equal precedence
        ("false && false || echo a; echo b", "a\nb\n"),
        ("! true; echo $?; ! false; echo $?", "1\n0\n"),
        ("! false | true; echo $?", "1\n"), // `!` covers the pipeline
        ("true && ! sh -c 'exit 3' && echo a", "a\n"),
        ("false | true && echo a", "a\n"),
        ("true || exit 4; echo a", "a\n"),
        ("true &&\n\n echo a |\n cat", "a\n"),
        ("echo a;echo b;\n\n", "a\nb\n"),
    ]);
}

#[test]
fn variables_and_quoting() {
    check(&[
        ("x=1; y=$x$x; echo $y ${y}0 $y-", "11 110 11-\n"),
        ("x=1 y=$x; echo $y", "1\n"), // assigned from left to right
        ("x='a  b'; echo $x \"$x\" '$x' \\$x", "a b a  b $x $x\n"),
        ("printf '[%s]' $x \"$x\" ''", "[][]"),
        ("x='*'; >f; echo $x \"$x\" *", "f * f\n"),
        (">b; >a; >.c; echo * [!a] no*", "a b b no*\n"),
        ("HOME=/h; echo ~ ~/x '~' x~", "/h /h/x ~ x~\n"),
        ("x=echo; $x a; x='echo b'; $x", "a\nb\n"),
        ("x=5 $nosuch; echo $x", "5\n"), // no command, so it is kept
        ("false; x=1; echo $?", "0\n"),
    ]);
}

#[test]
fn environment_of_commands() {
    let child = "sh -c 'echo [$x]'";
    for (script, stdout) in [
        ("x=1; CHILD", "[]\n"),
        ("x=1; export x; CHILD; x=2; CHILD", "[1]\n[2]\n"),
        ("export x=1; unset x; CHILD; x=2; CHILD", "[]\n[]\n"),
        ("x=1; x=2 CHILD; echo $x", "[2]\n1\n"),
        ("x=1 | x=2 CHILD", "[2]\n"),
        // The word is expanded before the assignment takes place.
        ("x=1; x=2 echo $x; echo $x", "1\n1\n"),
        // POSIX keeps assignments before a special builtin.
        ("x=1 :; echo $x", "1\n"),
        (
            "export x=\"a'b\"; export | grep ' x='",
            "export x='a'\\''b'\n",
        ),
        (
            "export 1x=1 2>/dev/null || unset 1x 2>/dev/null || echo a",
            "a\n",
        ),
    ] {
        check(&[(&script.replace("CHILD", child), stdout)]);
    }
}

#[test]
fn special_parameters() {
    check(&[
        ("false; echo $? $?; echo $?", "1 1\n0\n"),
        ("sh -c 'exit 300'; echo $?", "44\n"),
        // `$$` is the shell itself, also in a pipeline.
        (
            "echo $$ >f; echo $$ | cat >>f; sh -c 'echo $PPID' >>f; uniq f >g; grep -c . g",
            "1\n",
        ),
        (
            "echo [$!]; true & echo $! >f; grep -c '^[0-9][0-9]*$' f",
            "[]\n1\n",
        ),
    ]);
}

#[test]
fn ppid_is_the_process_that_started_the_shell() {
    let mut cmd = Command::new("sh");
    // A value from the environment is not believed.
    let script = "PPID=1 \"$0\" -c 'echo $PPID; PPID=2; echo $PPID'; echo $$";
    cmd.args(["-c", script]).arg(shell());
    let out = run_command(cmd, b"").stdout;
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines[0], lines[2], "{out}");
}

#[test]
fn script_file_with_arguments() {
    let dir = Dir::new();
    dir.write(
        "script",
        "#!/usr/bin/env pitot\n\
         echo $0 $# $1 $3 ${2}\n\
         printf '<%s>' \"$@\"; echo\n\
         printf '<%s>' $@ \"$*\"; echo\n\
         exit 9\necho not reached",
    );
    let out = dir.run(&["script", "a b", "", "-c"]);
    assert_eq!(
        out.stdout,
        "script 3 a b -c\n<a b><><-c>\n<a><b><-c><a b  -c>\n"
    );
    assert_eq!(out.status, 9);
}

#[test]
fn command_string_with_arguments() {
    let dir = Dir::new();
    let script = "echo $0 $# $1 $2";
    assert_eq!(dir.run(&["-c", script, "name", "a"]).stdout, "name 1 a\n");
    let own_name = format!("{} 0\n", shell().display());
    assert_eq!(dir.run(&["-c", script]).stdout, own_name);
    // Standard input belongs to the commands.
    let out = run_command(dir.command(&["-c", "cat; echo end"]), b"data\n");
    assert_eq!(out.stdout, "data\nend\n");
}

/// What terminals, editors and `ssh` pass to a shell.
#[test]
fn options_that_other_programs_use() {
    let dir = Dir::new();
    let script = "echo $0 $# $1";
    for flags in [
        &["-lc"][..],
        &["-l", "-i", "-c"],
        &["--login", "-c"],
        &["-ic"],
        &["-c", "--"],
    ] {
        let args = [flags, &[script, "name", "-x"]].concat();
        assert_eq!(dir.run(&args).stdout, "name 1 -x\n", "{flags:?}");
    }
    dir.write("file", script);
    assert_eq!(dir.run(&["-l", "file", "-c"]).stdout, "file 1 -c\n");
    for flags in [&["-s", "a"][..], &["-ls", "a"], &["-l", "-s", "--", "a"]] {
        let out = run_command(dir.command(flags), b"echo $# $1\n");
        assert_eq!(out.stdout, "1 a\n", "{flags:?}");
    }
    // These would change what a script means.
    for flag in ["-e", "-x", "-ec", "-lu", "--posix"] {
        let out = dir.run(&[flag, script]);
        assert_eq!((out.stdout.as_str(), out.status), ("", 2), "{flag}");
        assert!(out.stderr.contains("unknown option"), "{flag}");
    }
}

#[test]
fn kill_sends_signals_to_processes_and_jobs() {
    check(&[
        ("sleep 30 & kill $!; wait $!; echo $?", "143\n"),
        ("sleep 30 & kill -9 $!; wait $!; echo $?", "137\n"),
        (
            "sleep 30 & kill -s TERM x %1 2>f; echo $?; wait $!; echo $?; grep -c 'kill: x: ' f",
            "1\n143\n1\n",
        ),
        (
            "sleep 30 | sleep 31 & kill -SIGKILL %1; wait %1; echo $?",
            "137\n",
        ),
        ("sleep 30 & kill -0 $! && kill -- $! && echo a; wait", "a\n"),
        // What the builtin does not know goes to the program.
        (
            "sleep 30 & PATH=/nosuch; kill $!; wait $!; echo $?",
            "143\n",
        ),
        ("sleep 30 & kill -s term $!; wait $!; echo $?", "143\n"),
        ("sleep 30 & kill -s term %1; wait $!; echo $?", "143\n"),
        (
            "sleep 30 & sleep 31 & kill %sleep 2>f; kill %1 %2; grep -c ambiguous f",
            "1\n",
        ),
        (
            "kill %1 2>f || kill -NO %1 2>>f || kill -9 x %1 2>>f || grep -c . f",
            "4\n",
        ),
        (
            "true & sleep 0.2; kill %1 2>f; grep -c 'already finished' f",
            "1\n",
        ),
        ("true & wait; kill %1 2>f; grep -c 'no such job' f", "1\n"),
    ]);
}

#[test]
fn status_of_the_shell() {
    let dir = Dir::new();
    dir.write("bad", "echo first\necho second; echo a | | b\necho third\n");
    for (args, stdout, status) in [
        (&["-c", ""][..], "", 0),
        (&["-c", "true; false"], "", 1),
        (&["-c", "false; exit"], "", 1),
        (&["-c", "exit 300; echo a"], "", 44),
        (&["-c", "exit 3 && echo a"], "", 3),
        (&["-c", "! exit 3"], "", 3),
        (&["-c", "exit x"], "", 2),
        (&["-c", "kill -TERM $$"], "", 143),
        (&["-c"], "", 2),
        (&["--nosuch"], "", 2),
        (&["nosuch"], "", 127),
        // A line with a syntax error does not run at all, and ends the script.
        (&["bad"], "first\n", 2),
    ] {
        let out = dir.run(args);
        let got = (out.stdout.as_str(), out.status);
        assert_eq!(got, (stdout, status), "{args:?}");
    }
}

#[test]
fn commands_that_cannot_run() {
    let dir = Dir::new();
    dir.write("plain", "");
    fs::create_dir(dir.path.join("sub")).unwrap();
    for (cmd, status) in [
        ("nosuchcmd", 127),
        ("true | nosuchcmd", 127),
        ("./nosuch", 127),
        ("PATH=/nosuch; ls", 127),
        ("./plain", 126),
        ("./sub", 126),
        ("PATH=.; plain", 126),
    ] {
        let out = dir.run(&["-c", cmd]);
        assert_eq!(out.status, status, "{cmd}");
        assert_eq!(out.stderr.lines().count(), 1, "{cmd}: {}", out.stderr);
    }
}

#[test]
fn a_directory_in_path_is_not_a_command() {
    let dir = Dir::new();
    fs::create_dir(dir.path.join("sub")).unwrap();
    for cmd in ["PATH=.; sub", "''"] {
        assert_eq!(dir.run(&["-c", cmd]).status, 127, "{cmd}");
    }
}

#[test]
fn cd_follows_the_logical_path() {
    let dir = Dir::new();
    fs::create_dir_all(dir.path.join("real/sub")).unwrap();
    symlink("real/sub", dir.path.join("link")).unwrap();
    dir.write("file", "");
    let here = dir.path.display();
    for (script, stdout) in [
        (
            "cd link; pwd; sh -c 'echo $PWD'",
            format!("{here}/link\n{here}/link\n"),
        ),
        ("cd link; cd ..; pwd", format!("{here}\n")),
        ("cd link/../real//./sub/; pwd", format!("{here}/real/sub\n")),
        (
            "cd real; cd -; echo $OLDPWD",
            format!("{here}\n{here}/real\n"),
        ),
        ("HOME=/; cd real; cd; pwd", "/\n".into()),
        ("cd ../../../../../../../../..; pwd", "/\n".into()),
        (
            "cd nosuch || cd file || cd a b || cd - || pwd",
            format!("{here}\n"),
        ),
        ("unset HOME; cd || echo failed", "failed\n".into()),
    ] {
        let out = dir.run(&["-c", script]);
        assert_eq!(out.stdout, stdout, "{script}");
    }
}

#[test]
fn cd_fails_if_a_component_before_dot_dot_is_missing() {
    check(&[("cd nosuch/.. 2>/dev/null || echo failed", "failed\n")]);
}

#[test]
fn pwd_is_set_at_startup() {
    let dir = Dir::new();
    for inherited in [None, Some("/")] {
        let mut cmd = dir.command(&["-c", "echo $PWD"]);
        cmd.env_remove("PWD").envs(inherited.map(|v| ("PWD", v)));
        let out = run_command(cmd, b"");
        let want = format!("{}\n", dir.path.display());
        assert_eq!(out.stdout, want, "inherited: {inherited:?}");
    }
}

#[test]
fn background_and_wait() {
    check(&[
        ("sh -c 'exit 3' & wait $!; echo $?", "3\n"),
        ("sh -c 'exit 3' & sh -c 'exit 4' & wait; echo $?", "0\n"),
        (
            "sh -c 'exit 3' & a=$!; sh -c 'exit 4' & wait $! $a; echo $?",
            "3\n",
        ),
        ("sh -c 'exit 3' | sh -c 'exit 4' & wait $!; echo $?", "4\n"),
        ("false || sh -c 'exit 5' & wait $!; echo $?", "5\n"),
        ("sleep 30 & kill $!; wait $!; echo $?", "143\n"),
        ("wait; echo $?; wait 1 2>/dev/null; echo $?", "0\n127\n"),
        ("false; true & echo $?; wait", "0\n"),
        ("x=1 & cd / & wait; echo [$x]; ls", "[]\n"),
        // Would block for ever if the reader were not in the background.
        ("mkfifo p; cat p & echo a >p; wait", "a\n"),
        // With no job control, `&` protects from the keyboard's Ctrl-C.
        ("sh -c 'kill -INT $$; echo a' & wait $!", "a\n"),
        ("sh -c 'kill -INT $$; echo a'; echo $?", "130\n"),
    ]);
}

/// From a file the shell reads more than one line at once, but the commands must
/// not notice.
#[test]
fn commands_read_what_follows_them_in_a_file() {
    let dir = Dir::new();
    let long = "x".repeat(10_000);
    for (script, stdout) in [
        ("cat\none\ntwo".to_string(), "one\ntwo".to_string()),
        (
            "sh -c 'read a; echo \"<$a>\"'\none\necho b\ncat | cat\ntwo\n".into(),
            "<one>\nb\ntwo\n".into(),
        ),
        (
            format!("echo {long}\ncat\n{long}\n"),
            format!("{long}\n{long}\n"),
        ),
        (
            // It adds to the file that it is read from.
            "echo 'echo c' >>script\necho b\n".into(),
            "b\nc\n".into(),
        ),
        ("echo a\nexit 0\necho b\n".into(), "a\n".into()),
        (
            "echo 'a\nb' \\\n c; cat\nrest\n".into(),
            "a\nb c\nrest\n".into(),
        ),
    ] {
        dir.write("script", &script);
        let mut cmd = dir.command(&[]);
        cmd.stdin(fs::File::open(dir.path.join("script")).unwrap());
        let out = cmd.output().unwrap();
        let got = String::from_utf8_lossy(&out.stdout);
        assert_eq!(got, stdout, "{}", &script[..script.len().min(80)]);
    }
}

#[test]
fn background_commands_do_not_read_the_script() {
    let out = common::sh("cat &\nwait\necho a\n");
    assert_eq!(out.stdout, "a\n");
}

#[test]
fn finished_background_jobs_are_reaped() {
    // `kill -0` succeeds on a zombie, so this ends only when the shell has
    // collected the child. The status must still be there for `wait`.
    check(&[(
        "sh -c 'exit 3' &\n\
         sh -c 'while kill -0 $1 2>/dev/null; do sleep 0.01; done' sh $!\n\
         wait $!; echo $?",
        "3\n",
    )]);
}

#[test]
fn comments_and_line_continuations() {
    check(&[
        ("# a\necho b # c 'd\necho e#f '#' \\# #", "b\ne#f # #\n"),
        (
            "echo a \\\n b; ec\\\nho c\\\nd \"e\\\nf\" 'g\\\nh'",
            "a b\ncd ef g\\\nh\n",
        ),
        ("echo 'a\nb'", "a\nb\n"),
        ("# a \\\necho b", "b\n"), // a comment is not continued
    ]);
}

/// Each second line is part of the first or a command of its own, depending on
/// how many backslashes come before it.
#[test]
fn only_an_unescaped_backslash_continues_a_line() {
    check(&[
        ("echo a\\\necho b", "aecho b\n"),
        ("echo a\\\\\necho b", "a\\\nb\n"),
        ("echo a\\\\\\\necho b", "a\\echo b\n"),
        ("echo a\\\\\\\\\necho b", "a\\\\\nb\n"),
        ("echo \"a\\\\\\\nb\"", "a\\b\n"),
        ("echo a # b \\\necho c", "a\nc\n"),
        ("echo a\\\\\\\n", "a\\\n"), // nothing follows
        ("echo a\\\n\\\n", "a\n"),
        ("echo a\\\\\n\\\n", "a\\\n"),
    ]);
}

#[test]
fn unsupported_syntax_is_refused() {
    for (script, message) in [
        ("cat <<X\nX", "here-documents"),
        ("echo $(ls)", "command substitution"),
        ("echo \"`ls`\"", "command substitution"),
        ("echo $((1+1))", "arithmetic"),
        ("if true; then ls; fi", "`if`"),
        ("for x in a; do ls; done", "`for`"),
        ("while true; do ls; done", "`while`"),
        ("select x in a; do ls; done", "`select`"),
        ("coproc ls", "`coproc`"),
        ("echo ${x:-a\nb}", "only `${name}`"),
        ("case a in a) ls;; esac", "not supported"),
        ("{ ls; }", "`{`"),
        ("(ls)", "subshells"),
        ("f() { ls; }", "functions"),
        ("echo ${x:-a}", "`${x:-a}`"),
        ("cat <>f", "`<>`"),
        ("cat <(ls)", "process substitution"),
        ("ls &>f", "`&>`"),
        ("mkdir a{b,c}", "brace expansion"),
        ("ls &>>f", "use `>>file 2>&1`"),
        ("echo $'a'", "`$'...'`"),
        ("echo $-", "`$-`"),
    ] {
        let out = c(&format!("echo a; {script}"));
        assert_eq!((out.stdout.as_str(), out.status), ("", 2), "{script}");
        let error = out.stderr.lines().next().unwrap_or_default();
        assert!(
            error.starts_with("pitot: syntax error: ") && error.contains(message),
            "{script}: {error}"
        );
    }
}

/// Without these a script would go on and do something else than it says.
#[test]
fn a_missing_builtin_stops_a_script() {
    for name in [
        "alias", "break", "continue", "exec", "fc", "getopts", "hash", "read", "readonly",
        "return", "set", "times", "trap", "ulimit", "unalias", "local", "declare", "shopt",
    ] {
        let message = format!("the builtin `{name}` is not supported\n");
        // By name nothing on the line runs, as for syntax. A name that comes from
        // a variable is only known when its turn comes.
        for (script, stdout) in [
            (format!("echo a\necho b; {name} x; echo c\necho d"), "a\n"),
            (format!("echo a\n''{name} | cat\necho d"), "a\n"),
            (format!("x={name}; echo b; $x y; echo c\necho d"), "b\n"),
            (format!("x={name}; echo b; echo c | $x y\necho d"), "b\n"),
            (format!("x={name}; echo b; $x &\necho d"), "b\n"),
            (format!("echo b; command {name}; echo c"), "b\n"),
        ] {
            let out = c(&script);
            assert_eq!((out.stdout.as_str(), out.status), (stdout, 2), "{script}");
            assert!(out.stderr.ends_with(&message), "{script}: {}", out.stderr);
        }
        // macOS has programs of some of these names, which do nothing.
        assert_eq!(c(&format!("command -v {name}")).stdout, "", "{name}");
    }
    check(&[(
        "echo set read; ./set 2>/dev/null || echo b",
        "set read\nb\n",
    )]);
}

#[test]
fn what_cannot_be_redirected_or_understood_is_refused() {
    let dir = Dir::new();
    dir.write("s", "echo in\n");
    dir.write("self", ". ./self\n");
    dir.write("f", "precious");
    for (script, message) in [
        (". ./s >f; echo no", ".: cannot be redirected here"),
        (
            "eval 'echo a' >f; echo no",
            "eval: cannot be redirected here",
        ),
        ("umask go=; echo no", "umask: go=: not an octal mask"),
        ("umask 1777; echo no", "umask: 1777: not an octal mask"),
        (". ./self; echo no", "too many `.`"),
        (". ./nosuch; echo no", "./nosuch: No such file or directory"),
        ("command -p set -e; echo no", "usage: command"),
        (". ./s argument; echo no", "arguments are not supported"),
        ("umask 022 x; echo no", "usage: umask"),
    ] {
        let out = dir.run(&["-c", script]);
        assert_eq!((out.stdout.as_str(), out.status), ("", 2), "{script}");
        assert!(out.stderr.contains(message), "{script}: {}", out.stderr);
    }
    let kept = fs::read_to_string(dir.path.join("f")).unwrap();
    assert_eq!(kept, "precious"); // refused before the file was emptied
    // In a pipeline the redirection applies to the stage's own process.
    assert_eq!(
        dir.run(&["-c", ". ./s 2>&1 | cat; source s"]).stdout,
        "in\nin\n"
    );
    assert_eq!(dir.run(&["-c", "shift; echo no"]).stdout, "");
}

/// Compares the time for 16 times the input, not with a fixed limit. Linear
/// growth gives a factor of up to 16, and quadratic growth about 256, which
/// leaves room for a busy machine.
#[test]
fn time_grows_in_proportion_to_the_input() {
    type Generate = fn(usize) -> String;
    let cases: [(&str, Generate); 9] = [
        ("continued lines", |n| format!(": {}\n", "a \\\n".repeat(n))),
        ("a quoted string", |n| {
            format!(": '{}'\n", "some text\n".repeat(n))
        }),
        ("a double-quoted string", |n| {
            format!(": \"{}\"\n", "some text\n".repeat(n))
        }),
        ("a long list", |n| format!("{}:\n", ": &&\n".repeat(n))),
        ("a long pipeline refused at its end", |n| {
            format!("{}| :\n", ": |\n".repeat(n))
        }),
        ("blank lines in a list", |n| {
            format!(": &&\n{}:\n", "\n".repeat(n))
        }),
        ("an unclosed brace", |n| {
            format!(": ${{x\n{}", ": a\n".repeat(n))
        }),
        ("open braces in a word", |n| {
            format!(": {}\n", "{$x".repeat(n))
        }),
        ("many commands", |n| ": a b\n".repeat(n)),
    ];
    let dir = Dir::new();
    let time = |script: &str| {
        dir.write("script", script);
        let run = || {
            let start = std::time::Instant::now();
            dir.run(&["script"]); // fails if it takes too long
            start.elapsed()
        };
        (0..3).map(|_| run()).min().unwrap()
    };
    for (name, generate) in cases {
        let (small, large) = (time(&generate(1_000)), time(&generate(16_000)));
        let factor = large.as_secs_f64() / small.as_secs_f64();
        assert!(
            factor < 64.0,
            "{name}: {small:?}, then {large:?} for 16 times as much"
        );
    }
}

#[test]
fn large_and_endless_pipelines() {
    check(&[
        (
            "head -c 20000000 /dev/zero | cat | cat | wc -c | tr -d ' '",
            "20000000\n",
        ),
        (
            "yes | cat | cat | cat | cat | cat | head -n 2; echo $?",
            "y\ny\n0\n",
        ),
        ("yes | true | echo a", "a\n"),
    ]);
}

#[test]
fn a_pipeline_of_200_stages_fits_in_the_macos_descriptor_limit() {
    // macOS allows 256 open files by default. Two per link do not fit, so the
    // shell cannot create all the pipes before the first fork.
    let dir = Dir::new();
    dir.write(
        "script",
        &format!("echo a {}\necho $?\n", "| cat ".repeat(199)),
    );
    let mut cmd = Command::new("sh");
    cmd.args(["-c", "ulimit -n 256; exec \"$0\" script"])
        .arg(shell())
        .current_dir(&dir.path)
        .env_remove("PITOT_FLIGHT");
    let out = run_command(cmd, b"");
    assert_eq!(out.stdout, "a\n0\n", "{}", out.stderr);
}

/// The children must have the descriptors they would have without the shell,
/// however they are started.
#[test]
#[cfg(target_os = "linux")]
fn no_descriptors_leak_into_children() {
    use std::os::unix::fs::PermissionsExt;
    let dir = Dir::new();
    let mut ls = Command::new("ls");
    ls.arg("/proc/self/fd");
    let want = run_command(ls, b"").stdout;
    dir.write("ls", "#!/bin/sh\nexec /bin/ls /proc/self/fd\n");
    fs::set_permissions(dir.path.join("ls"), PermissionsExt::from_mode(0o755)).unwrap();
    for script in [
        "./ls",
        "true | ./ls | cat | cat",
        "./ls 2>&1 >f 5>g 5>&-; cat f",
        "true && ./ls & wait",
        "mkfifo p; cat <p | cat & ./ls; : >p; wait",
    ] {
        for flight in ["off", "on"] {
            let mut cmd = dir.command(&["-c", script]);
            cmd.env("PITOT_FLIGHT", flight);
            let out = run_command(cmd, b"");
            assert_eq!(out.stdout, want, "{script} (flight {flight})");
        }
    }
}

/// An ignored SIGCHLD survives `exec`, and then the kernel throws exit statuses
/// away before the shell can read them.
#[test]
fn an_inherited_ignored_sigchld_does_not_hide_failures() {
    use std::os::unix::process::CommandExt;
    let mut cmd = Command::new(shell());
    cmd.args(["-c", "false; echo $?; false && echo wrong"]);
    // SAFETY: `signal` is async-signal-safe.
    unsafe {
        cmd.pre_exec(|| {
            libc::signal(libc::SIGCHLD, libc::SIG_IGN);
            Ok(())
        });
    }
    assert_eq!(run_command(cmd, b"").stdout, "1\n");
}

#[test]
fn a_deleted_working_directory_is_not_mistaken_for_another() {
    let dir = tempfile::tempdir().unwrap();
    let script = format!(
        "cd {0}; mkdir gone; cd gone; rmdir ../gone; pwd; echo $?; cd ..; echo $?; pwd\n",
        dir.path().canonicalize().unwrap().display()
    );
    let out = sh(script);
    let lines: Vec<&str> = out.stdout.lines().collect();
    assert_eq!(lines[0], "1", "{}", out.stderr);
}

#[test]
fn a_failed_start_leaves_a_usable_shell() {
    // Too few descriptors for the pipes of a long recorded pipeline.
    let long = vec!["cat"; 40].join(" | ");
    let mut cmd = Command::new("sh");
    cmd.args(["-c", "ulimit -n 30; exec \"$0\""]).arg(shell());
    cmd.env("PITOT_FLIGHT", "on");
    let out = run_command(cmd, format!("echo a | {long}\necho $?\n").as_bytes());
    assert_eq!(out.stdout, "a\n0\n", "{}", out.stderr);
    assert!(out.stderr.contains("not recording"), "{}", out.stderr);
}
