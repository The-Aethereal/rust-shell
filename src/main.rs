//! pitot: a Unix shell with a flight recorder for pipelines.

mod ast;
mod builtins;
mod editor;
mod env;
mod exec;
mod expand;
mod flight;
mod glob;
mod jobs;
mod lexer;
mod parser;
mod redirect;
mod relay;
mod sys;

use ast::{Bytes, Item};
use editor::{Line, LineEditor};
use env::Env;
use exec::{Shell, Terminal, warn};
use jobs::State;
use lexer::SyntaxError;
use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::signal::Signal;
use nix::sys::stat::fstat;
use nix::unistd::{Whence, lseek};
use parser::Source;
use std::ffi::OsStr;
use std::fs::DirBuilder;
use std::io::{IsTerminal, Write};
use std::os::fd::AsFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::PathBuf;

pub const HELP: &str = "\
pitot: a Unix shell with a flight recorder for pipelines

usage: pitot [-s [ARG]...]        interactive, or read commands from stdin
       pitot FILE [ARG]...        run a script
       pitot -c COMMANDS [NAME [ARG]...]

-l, --login and -i are accepted, because terminals and editors use them, and
change nothing: there is no startup file.

After a pipeline (recorded by default in an interactive shell):
  flight                          show what each stage did
  peek N                          print what stage N passed to stage N+1
  resume N | command ...          continue from there with new stages

environment: PITOT_FLIGHT=on|off|SIZE   PITOT_HISTORY=FILE
";

/// Where commands come from.
enum Input {
    Terminal(Box<LineEditor>),
    /// A script or a `-c` string, already in memory, and how much was read.
    Text(Bytes, usize),
    /// Standard input, and whether it is a regular file.
    Stdin {
        is_file: bool,
    },
}

impl Input {
    /// The next line with its newline, or `None` at the end. `so_far` holds the
    /// earlier lines of an unfinished command.
    fn next_line(&mut self, sh: &mut Shell, so_far: &[u8]) -> Option<Bytes> {
        match self {
            Input::Terminal(editor) => {
                let prompt = if so_far.is_empty() { "$ " } else { "> " };
                let path = sh.env.get(b"PATH").unwrap_or_default();
                match editor.read_line(prompt, path) {
                    Line::Text(line) => {
                        // A leading space keeps the whole command private.
                        let first = so_far.first().or(line.as_bytes().first());
                        let private = first == Some(&b' ');
                        if !private && !line.trim().is_empty() && editor.remember(&line) {
                            sh.history.push(line.clone());
                        }
                        Some([line.as_bytes(), b"\n"].concat())
                    }
                    Line::Interrupted => Some(Bytes::new()),
                    Line::Eof => None,
                }
            }
            Input::Text(text, pos) => {
                let rest = &text[*pos..];
                let end = rest.iter().position(|&c| c == b'\n');
                let line = rest[..end.map_or(rest.len(), |i| i + 1)].to_vec();
                *pos += line.len();
                (!line.is_empty()).then_some(line)
            }
            // The commands being run share this input, and must find it right
            // after the line that started them. In a file the shell can read
            // ahead and go back. From anything else it takes one byte at a time.
            Input::Stdin { is_file } => {
                let mut line = Bytes::new();
                let mut buf = [0; 4096];
                let size = if *is_file { buf.len() } else { 1 };
                while let n @ 1.. = read_input(&mut buf[..size]) {
                    let newline = buf[..n].iter().position(|&c| c == b'\n');
                    let used = newline.map_or(n, |i| i + 1);
                    line.extend_from_slice(&buf[..used]);
                    if used < n {
                        #[allow(clippy::cast_possible_wrap)] // at most 4096
                        let back = -((n - used) as libc::off_t);
                        let _ = lseek(std::io::stdin(), back, Whence::SeekCur);
                    }
                    if newline.is_some() {
                        break;
                    }
                }
                (!line.is_empty()).then_some(line)
            }
        }
    }
}

/// Returns 0 at the end of the input.
fn read_input(buf: &mut [u8]) -> usize {
    loop {
        match nix::unistd::read(std::io::stdin(), buf) {
            Err(Errno::EINTR) => {}
            // Whoever started the shell left its input non-blocking.
            Err(Errno::EAGAIN) => {
                let stdin = std::io::stdin();
                let mut fds = [PollFd::new(stdin.as_fd(), PollFlags::POLLIN)];
                let _ = poll(&mut fds, PollTimeout::NONE);
            }
            result => return result.unwrap_or(0),
        }
    }
}

impl Shell {
    /// Runs the text of a file or a string inside the current command.
    pub fn run_text(&mut self, text: Bytes) -> i32 {
        const MAX_NESTING: usize = 200; // far from the end of the stack
        if self.nesting == MAX_NESTING {
            warn("too many `.` or `eval` inside each other");
            self.give_up();
            return 2;
        }
        self.nesting += 1;
        let ran = self.run_input(&mut Input::Text(text, 0));
        self.nesting -= 1;
        if ran { self.env.status } else { 0 }
    }

    /// Returns whether there was anything to run.
    fn run_input(&mut self, input: &mut Input) -> bool {
        let prompts = matches!(input, Input::Terminal(_));
        let nested = self.nesting > 0;
        let mut ran = false;
        let mut source = Source::default();
        while self.exit.is_none() {
            if source.text().is_empty() && !nested {
                self.abandoned = false;
                self.ending_by_failure = false;
                self.report_jobs();
            }
            let Some(line) = input.next_line(self, source.text()) else {
                if !source.text().is_empty() {
                    match source.finish() {
                        Ok(items) => self.run_command(&items, source.text(), nested),
                        Err(e) => self.refuse(&e),
                    }
                    ran = true;
                    source = Source::default();
                } else if !prompts || self.may_exit() {
                    break;
                }
                if prompts {
                    continue;
                }
                break;
            };
            if line.is_empty() {
                self.env.status = 130;
                source = Source::default();
                continue;
            }
            match source.add(&line) {
                Err(SyntaxError::Incomplete(_)) => continue,
                Err(e) => {
                    self.refuse(&e);
                    ran = true;
                    if !prompts {
                        break;
                    }
                }
                Ok(items) => {
                    ran |= !items.is_empty();
                    self.run_command(&items, source.text(), nested);
                    if nested && self.must_stop() {
                        break; // the text, and then the line it is part of
                    }
                }
            }
            source = Source::default();
        }
        ran
    }

    fn run_command(&mut self, items: &[Item], text: &[u8], nested: bool) {
        if !nested {
            self.private = text.starts_with(b" ");
            sys::set_interrupted(false);
        }
        let warned = self.exit_warned;
        self.run(items);
        if warned {
            self.exit_warned = false;
        }
    }

    fn refuse(&mut self, error: &SyntaxError) {
        warn(&error.to_string());
        self.env.status = 2;
        self.give_up();
    }

    fn release_terminal(&self) {
        if let Some(term) = &self.term {
            term.release();
        }
    }

    /// Refuses the first attempt to leave stopped jobs behind.
    pub fn may_exit(&mut self) -> bool {
        // A stopped job may have been killed since the last prompt.
        while self.jobs.collect(false, self.term.is_some()) == Ok(true) {}
        let stopped = |j: &jobs::Job| matches!(j.state(), State::Stopped(_));
        if self.term.is_none() || self.exit_warned || !self.jobs.list.iter().any(stopped) {
            return true;
        }
        warn("there are stopped jobs (exit again to leave anyway)");
        self.exit_warned = true;
        false
    }

    /// The logical working directory: `$PWD` while it is right. `None` if the
    /// directory no longer exists.
    pub fn cwd(&self) -> Option<Bytes> {
        let id = |path: &OsStr| std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino()));
        let here = id(OsStr::new("."));
        let real = builtins::physical_cwd()?;
        match self.env.get(b"PWD") {
            Some(pwd) if pwd.starts_with(b"/") && id(OsStr::from_bytes(pwd)) == here => {
                Some(pwd.to_vec())
            }
            _ => Some(real),
        }
    }
}

fn main() {
    let args: Vec<Bytes> = std::env::args_os().map(OsStringExt::into_vec).collect();
    std::process::exit(run(args));
}

fn run(mut args: Vec<Bytes>) -> i32 {
    let (mut from_argument, mut from_stdin) = (false, false);
    while args.get(1).is_some_and(|a| a.starts_with(b"-")) {
        let option = args.remove(1);
        match option.as_slice() {
            b"--help" => {
                let _ = std::io::stdout().write_all(HELP.as_bytes());
                return 0;
            }
            b"--version" => {
                let _ = writeln!(std::io::stdout(), "pitot {}", env!("CARGO_PKG_VERSION"));
                return 0;
            }
            b"--" | b"-" => break,
            b"--login" => {}
            // Several may be joined, as in `-lc`.
            [_, letters @ ..] if letters.iter().all(|c| b"cils".contains(c)) => {
                from_argument |= letters.contains(&b'c');
                from_stdin |= letters.contains(&b's');
            }
            _ => {
                let option = String::from_utf8_lossy(&option);
                warn(&format!("{option}: unknown option"));
                return 2;
            }
        }
    }
    let stdin = std::io::stdin();
    let is_file = fstat(&stdin).is_ok_and(|s| s.st_mode & libc::S_IFMT == libc::S_IFREG)
        && lseek(&stdin, 0, Whence::SeekCur).is_ok(); // some special files cannot
    let mut input = Input::Stdin { is_file };
    match args.get(1) {
        None if from_argument => {
            warn("-c needs an argument");
            return 2;
        }
        Some(_) if from_argument => {
            input = Input::Text(args.remove(1), 0);
            if args.len() > 1 {
                args.remove(0); // the next argument becomes $0
            }
        }
        Some(script) if !from_stdin => {
            match std::fs::read(OsStr::from_bytes(script)) {
                Ok(text) => input = Input::Text(text, 0),
                Err(e) => {
                    warn(&format!("{}: {e}", String::from_utf8_lossy(script)));
                    return 127;
                }
            }
            args.remove(0);
        }
        _ => {}
    }

    // An ignored SIGCHLD is inherited across exec, and makes the kernel discard
    // the exit statuses that a shell depends on.
    sys::set_default(Signal::SIGCHLD);
    // Under `ulimit -f` this would kill the shell when it writes to a recording,
    // the history or a file of `echo`. The write now fails with EFBIG instead.
    sys::ignore_file_size_signal();
    let mut sh = Shell::new(Env::from_process(args));
    // POSIX: not taken from the environment. It must have a value, or restoring
    // it with `IFS=$old` would turn field splitting off.
    sh.env.unset(b"IFS");
    sh.env.set(b"IFS", expand::DEFAULT_IFS.to_vec());
    sh.env.unset(b"PPID");
    let parent = nix::unistd::getppid();
    sh.env.set(b"PPID", parent.to_string().into());
    if let Some(dir) = sh.cwd() {
        sh.env.set(b"PWD", dir);
    }
    // In `pitot | tee log` only the output goes elsewhere. The prompt can then go
    // to the terminal, except on one that rustyline does not support.
    let basic = matches!(sh.env.get(b"TERM"), Some(b"dumb" | b"cons25" | b"emacs"));
    let interactive = std::io::stdin().is_terminal()
        && (std::io::stdout().is_terminal() || (std::io::stderr().is_terminal() && !basic));
    if interactive && matches!(input, Input::Stdin { .. }) {
        match start_interactive(&mut sh) {
            Ok(editor) => input = Input::Terminal(Box::new(editor)),
            Err(e) => {
                warn(&format!("cannot use the terminal: {e}"));
                sh.release_terminal();
                return 1;
            }
        }
    }
    sh.flight.enabled = sh.interactive;
    match sh.env.get(b"PITOT_FLIGHT") {
        Some(b"on") => sh.flight.enabled = true,
        Some(b"off") => sh.flight.enabled = false,
        Some(size) => match flight::parse_size(&String::from_utf8_lossy(size)) {
            Some(limit) => {
                sh.flight.enabled = true;
                sh.flight.limit = limit;
            }
            None => warn("PITOT_FLIGHT: expected on, off or a size such as 64M"),
        },
        None => {}
    }
    sh.run_input(&mut input);
    sh.release_terminal();
    sh.exit.unwrap_or(sh.env.status)
}

/// `$PITOT_HISTORY`, or a file in the directory that the XDG specification sets
/// aside for this, which keeps the home directory tidy.
fn history_file(env: &Env) -> Option<PathBuf> {
    let path = |name: &str| {
        let value = env.get(name.as_bytes()).filter(|v| !v.is_empty());
        value.map(|v| PathBuf::from(OsStr::from_bytes(v)))
    };
    if env.get(b"PITOT_HISTORY").is_some() {
        return path("PITOT_HISTORY"); // empty: no history file
    }
    let home = path("HOME");
    // Where the first version had it.
    let old = home.as_ref().map(|h| h.join(".pitot_history"));
    if let Some(old) = old.filter(|f| f.exists()) {
        return Some(old);
    }
    let state = path("XDG_STATE_HOME").filter(|p| p.is_absolute());
    let dir = state
        .or_else(|| Some(home?.join(".local/state")))?
        .join("pitot");
    // Only for the owner, like the file itself. If this fails, so does saving.
    let _ = DirBuilder::new().recursive(true).mode(0o700).create(&dir);
    Some(dir.join("history"))
}

fn start_interactive(sh: &mut Shell) -> Result<LineEditor, Box<dyn std::error::Error>> {
    sh.interactive = true;
    sys::install_shell_signals();
    match Terminal::acquire() {
        Ok(term) => sh.term = Some(term),
        Err(e) => warn(&format!("no job control: {}", sys::reason(e))),
    }
    let editor = LineEditor::new(history_file(&sh.env))?;
    sh.history = editor.past_lines();
    Ok(editor)
}
