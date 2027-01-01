//! Commands implemented by the shell itself.

use crate::ast::Bytes;
use crate::env::{Env, split_assignment};
use crate::exec::{Shell, find_command};
use crate::flight::{self, Stage};
use crate::jobs::State;
use crate::redirect::Fds;
use crate::sys;
use nix::errno::Errno;
use nix::sys::signal::{self, Signal};
use nix::unistd::Pid;
use std::ffi::OsStr;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::FileExt;

type Builtin = fn(&mut Shell, &[Bytes], &Fds) -> i32;

const BUILTINS: [(&str, Builtin); 24] = [
    (".", source),
    (":", |_, _, _| 0),
    ("bg", bg),
    ("cd", cd),
    ("command", command),
    ("echo", echo),
    ("eval", eval),
    ("exit", exit),
    ("export", export),
    ("fg", fg),
    ("flight", flight),
    ("help", |_, _, io| print(io, "help", crate::HELP)),
    ("history", history),
    ("jobs", jobs),
    ("kill", kill),
    ("peek", peek),
    ("pwd", pwd),
    ("resume", resume),
    ("shift", shift),
    ("source", source),
    ("type", type_),
    ("umask", umask),
    ("unset", unset),
    ("wait", wait),
];

/// Builtins of POSIX sh, and then of bash, that this shell does not have. They
/// change the shell itself, so no program can stand in for them, and going on
/// without them would run a script that is only half understood: after `set -e`
/// it would not stop at errors. macOS even has programs of some of these names,
/// which do nothing and succeed.
const MISSING: [&str; 27] = [
    "alias",
    "break",
    "continue",
    "exec",
    "fc",
    "getopts",
    "hash",
    "read",
    "readonly",
    "return",
    "set",
    "times",
    "trap",
    "ulimit",
    "unalias", // POSIX
    "builtin",
    "declare",
    "dirs",
    "disown",
    "let",
    "local",
    "mapfile",
    "popd",
    "pushd",
    "readarray",
    "shopt",
    "typeset", // bash
];

pub fn is_missing(name: &[u8]) -> bool {
    MISSING.iter().any(|m| m.as_bytes() == name)
}

pub fn refusal(name: &[u8]) -> String {
    format!("the builtin `{}` is not supported", text(name))
}

pub fn names() -> impl Iterator<Item = &'static str> {
    BUILTINS.iter().map(|(name, _)| *name)
}

pub fn find(name: &[u8]) -> Option<Builtin> {
    let (_, run) = BUILTINS.iter().find(|(n, _)| n.as_bytes() == name)?;
    Some(*run)
}

/// POSIX "special" builtins, whose preceding assignments persist.
pub fn is_special(name: &[u8]) -> bool {
    matches!(
        name,
        b"." | b":" | b"eval" | b"exit" | b"export" | b"shift" | b"source" | b"unset"
    )
}

pub fn run(sh: &mut Shell, argv: &[Bytes], io: &Fds) -> i32 {
    find(&argv[0]).map_or(127, |builtin| builtin(sh, &argv[1..], io))
}

fn text(arg: &[u8]) -> std::borrow::Cow<'_, str> {
    String::from_utf8_lossy(arg)
}

/// Writes a builtin's output and returns its exit status.
fn print(io: &Fds, name: &str, data: impl AsRef<[u8]>) -> i32 {
    match io.write(1, data.as_ref()) {
        Ok(()) => 0,
        Err(Errno::EINTR) => 128 + libc::SIGINT,
        Err(e) => {
            io.error(&format!("{name}: write error: {}", sys::reason(e)));
            1
        }
    }
}

fn fail(io: &Fds, msg: &str) -> i32 {
    io.error(msg);
    1
}

/// For a use of a builtin that is not supported. As with syntax, what follows
/// may rely on it.
fn refuse(sh: &mut Shell, io: &Fds, msg: &str) -> i32 {
    io.error(msg);
    sh.give_up();
    2
}

/// For a special builtin that was used correctly and failed.
fn fail_special(sh: &mut Shell, io: &Fds, msg: &str) -> i32 {
    io.error(msg);
    sh.special_failed = true;
    2
}

fn usage(io: &Fds, msg: &str) -> i32 {
    io.error(&format!("usage: {msg}"));
    2
}

fn echo(_: &mut Shell, args: &[Bytes], io: &Fds) -> i32 {
    let newline = args.first().is_none_or(|a| a != b"-n");
    let mut out = args[usize::from(!newline)..].join(&b' ');
    if newline {
        out.push(b'\n');
    }
    print(io, "echo", out)
}

fn exit(sh: &mut Shell, args: &[Bytes], io: &Fds) -> i32 {
    let code = match args {
        [] => sh.env.status,
        [n] => match text(n).parse::<i32>() {
            Ok(n) => n & 0xFF, // all that a parent process can see
            Err(_) => {
                io.error(&format!("exit: {}: not a number", text(n)));
                2
            }
        },
        // The one thing that is clear is that it should end.
        _ => return refuse(sh, io, "usage: exit [N]"),
    };
    if !sh.may_exit() {
        return 1;
    }
    sh.exit = Some(code);
    code
}

fn type_(sh: &mut Shell, args: &[Bytes], io: &Fds) -> i32 {
    let mut status = 0;
    for name in args {
        let shown = text(name);
        if find(name).is_some() {
            status |= print(io, "type", format!("{shown} is a shell builtin\n"));
        } else if let Ok(path) = find_command(&sh.env, name) {
            status |= print(io, "type", format!("{shown} is {}\n", text(&path)));
        } else {
            status |= fail(io, &format!("type: {shown}: not found"));
        }
    }
    status
}

/// `command NAME ...` never gets here: there are no functions to skip, so the
/// executor drops the word `command` and runs the rest.
fn command(sh: &mut Shell, args: &[Bytes], io: &Fds) -> i32 {
    let names = |rest: &[Bytes]| {
        rest.strip_prefix(&[b"--".to_vec()])
            .unwrap_or(rest)
            .to_vec()
    };
    match args {
        [] => 0,
        [end] if end == b"--" => 0,
        [flag, rest @ ..] if flag == b"-v" => {
            let names = names(rest);
            let mut status = if names.is_empty() { 0 } else { 127 };
            for name in names {
                let path = if find(&name).is_some() {
                    name
                } else if let Ok(path) = find_command(&sh.env, &name) {
                    path
                } else {
                    continue;
                };
                status = print(io, "command", [path.as_slice(), b"\n"].concat());
            }
            status
        }
        [flag, rest @ ..] if flag == b"-V" => type_(sh, &names(rest), io),
        _ => refuse(
            sh,
            io,
            "usage: command [-v | -V] NAME, or command NAME [ARG]...",
        ),
    }
}

/// `. FILE` runs the commands in a file as if they had been typed here.
fn source(sh: &mut Shell, args: &[Bytes], io: &Fds) -> i32 {
    let [name] = args else {
        return refuse(sh, io, "usage: . FILE (arguments are not supported)");
    };
    let mut path = name.clone();
    if !name.contains(&b'/') {
        // Unlike a command, the file need not be executable. As in bash, the
        // current directory comes last.
        let dirs = sh.env.get(b"PATH").unwrap_or_default();
        let dirs = dirs.split(|&c| c == b':');
        let mut paths = dirs.map(|d| [if d.is_empty() { b"." } else { d }, b"/", name].concat());
        let is_file = |p: &Bytes| std::path::Path::new(OsStr::from_bytes(p)).is_file();
        path = paths.find(is_file).unwrap_or(path);
    }
    match std::fs::read(OsStr::from_bytes(&path)) {
        Ok(text) => sh.run_text(text),
        Err(e) => {
            let reason = Errno::from_raw(e.raw_os_error().unwrap_or(0));
            let msg = format!("{}: {}", text(name), sys::reason(reason));
            fail_special(sh, io, &msg)
        }
    }
}

fn eval(sh: &mut Shell, args: &[Bytes], _: &Fds) -> i32 {
    sh.run_text(args.join(&b' '))
}

/// Builtins that run other commands in the shell itself.
pub fn runs_text(name: &[u8]) -> bool {
    matches!(name, b"." | b"eval" | b"source")
}

fn shift(sh: &mut Shell, args: &[Bytes], io: &Fds) -> i32 {
    let count = match args {
        [] => Some(1),
        [n] => text(n).parse::<usize>().ok(),
        _ => None,
    };
    match count {
        Some(n) if n < sh.env.args.len() => {
            sh.env.args.drain(1..=n);
            0
        }
        Some(_) => fail_special(sh, io, "shift: there are not that many arguments"),
        None => fail_special(sh, io, "usage: shift [N]"),
    }
}

fn umask(sh: &mut Shell, args: &[Bytes], io: &Fds) -> i32 {
    use nix::sys::stat::{Mode, umask};
    match args {
        [] => {
            let mask = umask(Mode::empty()); // the only way to ask is to set it
            umask(mask);
            print(io, "umask", format!("{:04o}\n", mask.bits()))
        }
        [mask] => {
            // `Mode`'s type differs between Linux and macOS.
            let bits = libc::mode_t::from_str_radix(&text(mask), 8).ok();
            if let Some(mode) = bits.filter(|b| *b <= 0o777).and_then(Mode::from_bits) {
                umask(mode);
                return 0;
            }
            // Going on would create files with the wrong mode.
            let msg = format!("umask: {}: not an octal mask", text(mask));
            refuse(sh, io, &msg)
        }
        _ => refuse(sh, io, "usage: umask [MASK]"),
    }
}

/// Splits off a leading `-P` (physical path) or `-L` (logical, the default).
fn path_mode(args: &[Bytes]) -> (bool, &[Bytes]) {
    let (physical, rest) = match args {
        [flag, rest @ ..] if flag == b"-P" => (true, rest),
        [flag, rest @ ..] if flag == b"-L" => (false, rest),
        _ => (false, args),
    };
    match rest {
        [end, rest @ ..] if end == b"--" => (physical, rest),
        _ => (physical, rest),
    }
}

fn cd(sh: &mut Shell, args: &[Bytes], io: &Fds) -> i32 {
    let (physical, args) = path_mode(args);
    let var = |name: &str| match sh.env.get(name.as_bytes()) {
        Some(v) if !v.is_empty() => Ok(v.to_vec()),
        _ => Err(format!("cd: {name} not set")),
    };
    let dash = args.first().is_some_and(|a| a == b"-");
    let target = match args {
        [] => var("HOME"),
        [_] if dash => var("OLDPWD"),
        [dir] => Ok(dir.clone()),
        _ => Err("cd: too many arguments".into()),
    };
    let target = match target {
        Ok(t) => t,
        Err(msg) => return fail(io, &msg),
    };
    // POSIX's default is the logical path: `cd link; cd ..` returns to where
    // `link` is, not to the parent of what it points to.
    let old = sh.cwd();
    let logical = match &old {
        Some(cwd) if !physical => normalize(cwd, &target).map(Some),
        _ => Ok(None), // as if relative to a directory without a name
    };
    let moved = logical.and_then(|logical| {
        let path = logical.as_ref().unwrap_or(&target);
        nix::unistd::chdir(OsStr::from_bytes(path))?;
        Ok(logical)
    });
    let new = match moved {
        Ok(Some(path)) => path,
        Ok(None) => physical_cwd().unwrap_or_else(|| target.clone()),
        Err(e) => return fail(io, &format!("cd: {}: {}", text(&target), sys::reason(e))),
    };
    sh.env.set(b"OLDPWD", old.unwrap_or_default());
    sh.env.set(b"PWD", new.clone());
    if dash {
        return print(io, "cd", [new.as_slice(), b"\n"].concat());
    }
    0
}

/// Joins a path to the current directory and resolves `.` and `..` textually.
/// As POSIX asks, what comes before a `..` must be a directory.
fn normalize(cwd: &[u8], path: &[u8]) -> Result<Bytes, Errno> {
    let full = if path.first() == Some(&b'/') {
        path.to_vec()
    } else {
        [cwd, b"/", path].concat()
    };
    let join = |parts: &[&[u8]]| [b"/".as_slice(), &parts.join(&b'/')].concat();
    let mut parts: Vec<&[u8]> = Vec::new();
    for part in full.split(|&c| c == b'/') {
        match part {
            b"" | b"." => {}
            b".." => {
                let meta = nix::sys::stat::stat(OsStr::from_bytes(&join(&parts)))?;
                if meta.st_mode & libc::S_IFMT != libc::S_IFDIR {
                    return Err(Errno::ENOTDIR);
                }
                parts.pop();
            }
            _ => parts.push(part),
        }
    }
    Ok(join(&parts))
}

/// The working directory without symbolic links, or `None` if it was deleted.
pub fn physical_cwd() -> Option<Bytes> {
    let dir = std::env::current_dir().ok()?;
    Some(dir.into_os_string().into_vec())
}

fn pwd(sh: &mut Shell, args: &[Bytes], io: &Fds) -> i32 {
    let (physical, _) = path_mode(args);
    match if physical { physical_cwd() } else { sh.cwd() } {
        Some(dir) => print(io, "pwd", [dir.as_slice(), b"\n"].concat()),
        None => fail(io, "pwd: the current directory no longer exists"),
    }
}

fn export(sh: &mut Shell, args: &[Bytes], io: &Fds) -> i32 {
    if args.is_empty() || args == [b"-p"] {
        let mut out = Bytes::new();
        for (name, value) in sh.env.exported() {
            out.extend([b"export ", name].concat());
            if let Some(value) = value {
                // Quoted so that a shell can read the output back.
                let quoted = value.split(|&c| c == b'\'').collect::<Vec<_>>();
                out.extend([b"='", quoted.join(br"'\''".as_slice()).as_slice(), b"'"].concat());
            }
            out.push(b'\n');
        }
        return print(io, "export", out);
    }
    let mut status = 0;
    for arg in args {
        match split_assignment(arg) {
            Some((name, value)) => {
                if let Some(value) = value {
                    sh.env.set(name, value.to_vec());
                }
                sh.env.export(name);
            }
            None => status = fail(io, &format!("export: {}: not a valid name", text(arg))),
        }
    }
    status
}

fn unset(sh: &mut Shell, args: &[Bytes], io: &Fds) -> i32 {
    let mut status = 0;
    let flags = args.iter().take_while(|a| *a == b"-v" || *a == b"--");
    for name in &args[flags.count()..] {
        if crate::lexer::is_name(name) {
            sh.env.unset(name);
        } else {
            status = fail(io, &format!("unset: {}: not a valid name", text(name)));
        }
    }
    status
}

fn history(sh: &mut Shell, _: &[Bytes], io: &Fds) -> i32 {
    let mut out = String::new();
    for (i, line) in sh.history.iter().enumerate() {
        out += &format!("{:>5}  {line}\n", i + 1);
    }
    print(io, "history", out)
}

fn jobs(sh: &mut Shell, args: &[Bytes], io: &Fds) -> i32 {
    let long = match args {
        [] => false,
        [flag] if flag == b"-l" => true,
        _ => return usage(io, "jobs [-l]"),
    };
    let control = sh.term.is_some();
    while sh.jobs.collect(false, control) == Ok(true) {}
    let list = &sh.jobs.list;
    let lines: String = list.iter().map(|j| sh.jobs.describe(j, long)).collect();
    sh.forget_reported();
    print(io, "jobs", lines)
}

fn fg(sh: &mut Shell, args: &[Bytes], io: &Fds) -> i32 {
    resume_job(sh, args, io, "fg", true)
}

fn bg(sh: &mut Shell, args: &[Bytes], io: &Fds) -> i32 {
    resume_job(sh, args, io, "bg", false)
}

fn resume_job(sh: &mut Shell, args: &[Bytes], io: &Fds, name: &str, foreground: bool) -> i32 {
    if sh.term.is_none() {
        return fail(io, &format!("{name}: no job control in this shell"));
    }
    if args.len() > 1 {
        return usage(io, &format!("{name} [%job]"));
    }
    while sh.jobs.collect(false, true) == Ok(true) {}
    let id = match sh.jobs.find(args.first().map(|a| text(a)).as_deref()) {
        Ok(id) => id,
        Err(msg) => return fail(io, &format!("{name}: {msg}")),
    };
    let Some(job) = sh.jobs.get(id) else { return 1 };
    if job.state().is_done() {
        return fail(io, &format!("{name}: job has already finished"));
    }
    let line = if foreground {
        format!("{}\n", job.text)
    } else {
        format!("[{id}] {} &\n", job.text)
    };
    print(io, name, line);
    sh.continue_job(id, foreground)
}

/// Whether the shell runs this command itself. Its own `kill` is there for jobs.
/// Otherwise the program is used, which knows more signals and options, unless
/// the system has none.
pub fn handles(env: &Env, argv: &[Bytes]) -> bool {
    let job = |a: &Bytes| a.starts_with(b"%");
    argv.first().is_some_and(|name| {
        let program = || name == b"kill" && find_command(env, name).is_ok();
        find(name).is_some() && (argv.iter().any(job) || !program())
    })
}

/// `kill [-s NAME | -NAME | -NUMBER] TARGET...`, where a target is a job, as in
/// `kill %1`, or a process.
fn kill(sh: &mut Shell, args: &[Bytes], io: &Fds) -> i32 {
    let words: Vec<_> = args.iter().map(|a| text(a)).collect();
    let words: Vec<&str> = words.iter().map(AsRef::as_ref).collect();
    let (name, targets) = match words.as_slice() {
        ["-s", name, rest @ ..] => (*name, rest),
        ["--", ..] => ("TERM", words.as_slice()),
        [flag, rest @ ..] if flag.starts_with('-') => (&flag[1..], rest),
        rest => ("TERM", rest),
    };
    let targets = targets.strip_prefix(&["--"]).unwrap_or(targets);
    if targets.is_empty() {
        return usage(io, "kill [-SIGNAL] PID or %JOB ...");
    }
    let Some(signal) = parse_signal(name) else {
        io.error(&format!("kill: {name}: unknown signal"));
        return 2;
    };
    let control = sh.term.is_some();
    while sh.jobs.collect(false, control) == Ok(true) {} // know who has ended
    let mut status = 0;
    for target in targets {
        if let Err(why) = kill_one(sh, target, signal) {
            status = fail(io, &format!("kill: {target}: {why}"));
        }
    }
    status
}

/// Accepts `9`, `KILL`, `SIGKILL` and `kill`. `Some(None)` is 0, which only
/// checks whether the process exists.
fn parse_signal(name: &str) -> Option<Option<Signal>> {
    if name == "0" {
        return Some(None);
    }
    let found = match name.parse::<i32>() {
        Ok(number) => Signal::try_from(number),
        Err(_) => {
            let name = name.to_ascii_uppercase();
            format!("SIG{}", name.trim_start_matches("SIG")).parse()
        }
    };
    found.ok().map(Some)
}

fn kill_one(sh: &Shell, target: &str, signal: Option<Signal>) -> Result<(), String> {
    let send = |pid, signal| signal::kill(Pid::from_raw(pid), signal).map_err(sys::reason);
    if !target.starts_with('%') {
        let pid = target.parse().map_err(|_| "not a process ID or %job")?;
        return send(pid, signal);
    }
    let id = sh.jobs.find(Some(target));
    let id = id.map_err(|e| e.replace(&format!("{target}: "), ""))?;
    let job = sh.jobs.get(id).ok_or("no such job")?;
    // With job control, a negative number means the whole process group.
    let pids: Vec<i32> = match job.pgid {
        Some(group) => vec![-group.as_raw()],
        None => {
            let alive = job.procs.iter().filter(|p| !p.state.is_done());
            alive.map(|p| p.pid.as_raw()).collect()
        }
    };
    if job.state().is_done() || pids.is_empty() {
        return Err("job has already finished".into());
    }
    for pid in pids {
        send(pid, signal)?;
        // On Linux a stopped process would only find out after `fg`. On macOS it
        // may be gone by now, which is an error for `kill` but not for the user.
        if matches!(signal, Some(Signal::SIGTERM | Signal::SIGHUP)) {
            let _ = send(pid, Some(Signal::SIGCONT));
        }
    }
    Ok(())
}

/// `wait` waits for every running job; `wait PID` or `wait %N` for one, whose
/// status it returns.
fn wait(sh: &mut Shell, args: &[Bytes], io: &Fds) -> i32 {
    if args.is_empty() {
        let ids: Vec<usize> = sh.jobs.list.iter().map(|j| j.id).collect();
        for id in ids {
            if wait_job(sh, id) == Err(Errno::EINTR) {
                return 128 + libc::SIGINT;
            }
        }
        return 0;
    }
    let mut status = 0;
    for arg in args {
        let arg = text(arg);
        let id = if arg.starts_with('%') {
            sh.jobs.find(Some(&arg)).ok()
        } else {
            let has_pid = |p: &crate::jobs::Proc| p.pid.to_string() == *arg;
            // The newest match: an older job's pid may have been reused.
            let mut jobs = sh.jobs.list.iter().rev();
            let job = jobs.find(|j| j.procs.iter().any(has_pid));
            job.map(|j| j.id)
        };
        status = match id.map(|id| wait_job(sh, id)) {
            Some(Ok(state)) => state.code(),
            Some(Err(_)) => return 128 + libc::SIGINT,
            None => {
                io.error(&format!("wait: {arg}: not a child of this shell"));
                127
            }
        };
    }
    status
}

fn wait_job(sh: &mut Shell, id: usize) -> Result<State, Errno> {
    let watch = sys::ChildWatch::new();
    loop {
        let Some(job) = sh.jobs.get(id) else {
            return Ok(State::Exited(127));
        };
        let state = job.state();
        if state != State::Running {
            if state.is_done()
                && let Some(job) = sh.jobs.remove(id)
                && sh.final_status(&job, state) != state.code()
            {
                return Ok(State::Exited(1));
            }
            return Ok(state);
        }
        if sh.interactive && sys::interrupted() {
            return Err(Errno::EINTR);
        }
        match sh.jobs.collect(false, sh.term.is_some()) {
            Ok(true) => {}
            Ok(false) => watch.sleep(),
            Err(_) => return Ok(State::Exited(127)),
        }
    }
}

/// `flight` reports on the last pipeline; its subcommands are settings.
fn flight(sh: &mut Shell, args: &[Bytes], io: &Fds) -> i32 {
    let words: Vec<_> = args.iter().map(|a| text(a)).collect();
    let words: Vec<&str> = words.iter().map(AsRef::as_ref).collect();
    match words.as_slice() {
        [] => match last_stages(sh) {
            Ok(stages) => {
                let mut report = flight::report(&stages);
                if !sh.flight.enabled {
                    report += "the recorder is off, so later pipelines are not shown\n";
                }
                print(io, "flight", report)
            }
            Err(msg) => fail(io, &format!("flight: {msg}")),
        },
        ["on"] => {
            sh.flight.enabled = true;
            0
        }
        ["off"] => {
            sh.flight.enabled = false;
            0
        }
        ["clear"] => {
            sh.flight.last = None;
            0
        }
        ["limit"] => {
            let line = format!("{} per link\n", flight::bytes(sh.flight.limit));
            print(io, "flight", line)
        }
        ["limit", size] => match flight::parse_size(size) {
            Some(limit) => {
                sh.flight.limit = limit;
                0
            }
            None => fail(io, &format!("flight: {size}: not a size (try 64M)")),
        },
        _ => usage(io, "flight [on | off | clear | limit [SIZE]]"),
    }
}

/// For `flight` and `peek`, which must be about the pipeline before them.
fn last_stages(sh: &mut Shell) -> Result<Vec<Stage>, String> {
    if sh.flight.skipped {
        sh.flight.last = None;
    }
    recorded_stages(sh)
}

fn recorded_stages(sh: &mut Shell) -> Result<Vec<Stage>, String> {
    // A stage that has just failed must not pass for one that is still running,
    // nor its output for complete.
    let control = sh.term.is_some();
    while sh.jobs.collect(false, control) == Ok(true) {}
    let Some(last) = &sh.flight.last else {
        let hint = if sh.flight.skipped {
            " (pipelines in a subshell are not recorded)"
        } else if sh.flight.enabled {
            ""
        } else {
            " (the recorder is off; turn it on with `flight on`)"
        };
        return Err(format!("no pipeline has been recorded{hint}"));
    };
    let stages = last.borrow().stages();
    stages.map_err(|e| format!("cannot read the recording: {e}"))
}

/// Looks up the output of stage `n`, counted from 1.
fn stage_index(stages: &[Stage], n: &str) -> Result<usize, String> {
    let last = stages.len() - 1;
    match n.parse::<usize>() {
        Ok(n) if (1..=last).contains(&n) => Ok(n - 1),
        Ok(n) if n == stages.len() => Err(format!(
            "stage {n} is the last one; its output was not kept"
        )),
        _ => Err(format!("{n}: expected a stage from 1 to {last}")),
    }
}

/// `peek N` prints what stage N wrote to stage N+1.
fn peek(sh: &mut Shell, args: &[Bytes], io: &Fds) -> i32 {
    let [n] = args else {
        return usage(io, "peek STAGE");
    };
    let found = last_stages(sh).and_then(|s| stage_index(&s, &text(n)).map(|i| (s, i)));
    let (stages, i) = match found {
        Ok(found) => found,
        Err(msg) => return fail(io, &format!("peek: {msg}")),
    };
    let status = copy_capture(&stages[i], io);
    let why = stages[i].capture.as_ref().and_then(|c| c.explain(i + 1));
    match why {
        // Reported after the data, where it is seen, and in the exit status.
        Some(why) if status == 0 => fail(io, &format!("peek: incomplete: {why}")),
        _ => status,
    }
}

fn copy_capture(stage: &Stage, io: &Fds) -> i32 {
    let Some(capture) = &stage.capture else {
        return 1;
    };
    let mut buf = vec![0; 64 * 1024];
    let mut pos = 0;
    while pos < capture.kept {
        let want = usize::try_from(capture.kept - pos).map_or(buf.len(), |n| n.min(buf.len()));
        let n = match capture.file.read_at(&mut buf[..want], pos) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => return fail(io, &format!("peek: {e}")),
        };
        let status = print(io, "peek", &buf[..n]);
        if status != 0 {
            return status;
        }
        pos += n as u64;
    }
    0
}

fn parse_resume(args: &[Bytes]) -> Option<(bool, String)> {
    match args {
        [n] => Some((false, text(n).into_owned())),
        [flag, n] if flag == b"--partial" => Some((true, text(n).into_owned())),
        _ => None,
    }
}

const RESUME_USAGE: &str = "usage: resume [--partial] STAGE | command ...";

/// Checks `resume N` before anything is started, and returns stages 1 to N of
/// the last recording. Refuses incomplete data unless told otherwise.
pub fn resume_source(sh: &mut Shell, args: &[Bytes]) -> Result<Vec<Stage>, String> {
    let (partial, n) = parse_resume(args).ok_or(RESUME_USAGE)?;
    let fail = |msg| format!("resume: {msg}");
    let mut stages = recorded_stages(sh).map_err(fail)?;
    let i = stage_index(&stages, &n).map_err(fail)?;
    let why = stages[i].capture.as_ref().and_then(|c| c.explain(i + 1));
    if let Some(why) = why.filter(|_| !partial) {
        return Err(format!(
            "resume: incomplete: {why}\n\
             pitot: use `resume --partial {n} | ...` to continue with what was kept"
        ));
    }
    stages.truncate(i + 1);
    stages.iter_mut().for_each(|s| s.reused = true);
    Ok(stages)
}

/// The first stage of `resume N | ...`: feeds the kept data to the new stages.
/// Normally `resume_source` has passed before the pipeline was started. It is
/// asked again for `eval "resume N" | ...`, where the shell could not see this
/// command, because incomplete data must not get through there either.
fn resume(sh: &mut Shell, args: &[Bytes], io: &Fds) -> i32 {
    let stages = if sh.in_pipeline {
        resume_source(sh, args)
    } else {
        Err(RESUME_USAGE.into())
    };
    match stages.as_deref() {
        Ok([.., last]) => copy_capture(last, io),
        Ok([]) => 2,
        Err(msg) => {
            io.error(msg);
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtins_are_sorted_and_found() {
        assert!(names().is_sorted());
        assert!(!names().any(|n| is_missing(n.as_bytes())));
        assert!(find(b"cd").is_some());
        assert!(find(b"ls").is_none());
    }

    #[test]
    fn signals_by_name_and_number() {
        for name in ["9", "KILL", "SIGKILL", "kill"] {
            assert_eq!(parse_signal(name), Some(Some(Signal::SIGKILL)), "{name}");
        }
        assert_eq!(parse_signal("0"), Some(None));
        for name in ["", "-9", "99", "NOPE"] {
            assert_eq!(parse_signal(name), None, "{name}");
        }
    }

    #[test]
    fn paths_are_normalized_textually() {
        for (path, want) in [
            ("b", "/usr/b"),
            ("..", "/"),
            ("../../..", "/"),
            ("./bin//../d/", "/usr/d"),
            ("/x/./y", "/x/y"),
            ("/", "/"),
        ] {
            let got = normalize(b"/usr", path.as_bytes()).unwrap();
            assert_eq!(text(&got), want, "{path}");
        }
        assert_eq!(normalize(b"/usr", b"nosuch/.."), Err(Errno::ENOENT));
    }
}
