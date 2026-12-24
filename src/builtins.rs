//! Commands implemented by the shell itself.

use crate::ast::Bytes;
use crate::env::split_assignment;
use crate::exec::{Shell, find_command};
use crate::flight::{self, Stage};
use crate::jobs::State;
use crate::redirect::Fds;
use crate::sys;
use nix::errno::Errno;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;

type Builtin = fn(&mut Shell, &[Bytes], &Fds) -> i32;

const BUILTINS: [(&str, Builtin); 16] = [
    (":", |_, _, _| 0),
    ("bg", bg),
    ("cd", cd),
    ("echo", echo),
    ("exit", exit),
    ("export", export),
    ("fg", fg),
    ("flight", flight),
    ("history", history),
    ("jobs", jobs),
    ("peek", peek),
    ("pwd", pwd),
    ("resume", resume),
    ("type", type_),
    ("unset", unset),
    ("wait", wait),
];

pub fn names() -> impl Iterator<Item = &'static str> {
    BUILTINS.iter().map(|(name, _)| *name)
}

pub fn find(name: &[u8]) -> Option<Builtin> {
    let (_, run) = BUILTINS.iter().find(|(n, _)| n.as_bytes() == name)?;
    Some(*run)
}

/// POSIX "special" builtins, whose preceding assignments persist.
pub fn is_special(name: &[u8]) -> bool {
    matches!(name, b":" | b"exit" | b"export" | b"unset")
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
            io.error(&format!("{name}: write error: {}", e.desc()));
            1
        }
    }
}

fn fail(io: &Fds, msg: &str) -> i32 {
    io.error(msg);
    1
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
        _ => return fail(io, "exit: too many arguments"),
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

fn cd(sh: &mut Shell, args: &[Bytes], io: &Fds) -> i32 {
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
    let new = normalize(&old, &target);
    if let Err(e) = std::env::set_current_dir(OsStr::from_bytes(&new)) {
        let e = Errno::from_raw(e.raw_os_error().unwrap_or(0));
        return fail(io, &format!("cd: {}: {}", text(&target), e.desc()));
    }
    sh.env.set(b"OLDPWD", old);
    sh.env.set(b"PWD", new.clone());
    if dash {
        return print(io, "cd", [new.as_slice(), b"\n"].concat());
    }
    0
}

/// Joins a path to the current directory and resolves `.` and `..` textually.
fn normalize(cwd: &[u8], path: &[u8]) -> Bytes {
    let full = if path.first() == Some(&b'/') {
        path.to_vec()
    } else {
        [cwd, b"/", path].concat()
    };
    let mut parts: Vec<&[u8]> = Vec::new();
    for part in full.split(|&c| c == b'/') {
        match part {
            b"" | b"." => {}
            b".." => {
                parts.pop();
            }
            _ => parts.push(part),
        }
    }
    [b"/".as_slice(), &parts.join(&b'/')].concat()
}

fn pwd(sh: &mut Shell, _: &[Bytes], io: &Fds) -> i32 {
    print(io, "pwd", [sh.cwd().as_slice(), b"\n"].concat())
}

fn export(sh: &mut Shell, args: &[Bytes], io: &Fds) -> i32 {
    if args.is_empty() || args == [b"-p"] {
        let mut out = Bytes::new();
        for (name, value) in sh.env.exported() {
            // Quoted so that the output can be read back by a shell.
            let quoted = text(value).replace('\'', r"'\''");
            out.extend(format!("export {}='{quoted}'\n", text(name)).bytes());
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
    for name in args {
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
    sh.jobs.forget_reported();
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
            let job = sh.jobs.list.iter().find(|j| j.procs.iter().any(has_pid));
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
    loop {
        let Some(job) = sh.jobs.get(id) else {
            return Ok(State::Exited(127));
        };
        let state = job.state();
        if state != State::Running {
            if state.is_done() {
                sh.jobs.remove(id);
            }
            return Ok(state);
        }
        match sh.jobs.collect(true, sh.term.is_some()) {
            Ok(_) => {}
            Err(Errno::EINTR) if !sys::take_interrupt() => {}
            Err(Errno::EINTR) => return Err(Errno::EINTR),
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
            Ok(stages) => print(io, "flight", flight::report(&stages)),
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

fn last_stages(sh: &Shell) -> Result<Vec<Stage>, String> {
    let Some(last) = &sh.flight.last else {
        return Err("no pipeline has been recorded".into());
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
pub fn resume_source(sh: &Shell, argv: &[Bytes]) -> Result<Vec<Stage>, String> {
    let (partial, n) = parse_resume(&argv[1..]).ok_or(RESUME_USAGE)?;
    let fail = |msg| format!("resume: {msg}");
    let mut stages = last_stages(sh).map_err(fail)?;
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
/// `resume_source` has already checked the arguments.
fn resume(sh: &mut Shell, args: &[Bytes], io: &Fds) -> i32 {
    if sh.in_pipeline
        && let Some((_, n)) = parse_resume(args)
        && let Ok(stages) = last_stages(sh)
        && let Ok(i) = stage_index(&stages, &n)
    {
        return copy_capture(&stages[i], io);
    }
    io.error(RESUME_USAGE);
    2
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtins_are_sorted_and_found() {
        assert!(names().is_sorted());
        assert!(find(b"cd").is_some());
        assert!(find(b"ls").is_none());
    }

    #[test]
    fn paths_are_normalized_textually() {
        for (path, want) in [
            ("b", "/a/b"),
            ("..", "/"),
            ("../../..", "/"),
            ("./b//c/../d/", "/a/b/d"),
            ("/x/./y", "/x/y"),
            ("/", "/"),
        ] {
            assert_eq!(text(&normalize(b"/a", path.as_bytes())), want, "{path}");
        }
    }
}
