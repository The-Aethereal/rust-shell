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

use ast::Bytes;
use editor::{Line, LineEditor};
use env::Env;
use exec::{Shell, Terminal, warn};
use jobs::State;
use lexer::SyntaxError;
use std::ffi::OsStr;
use std::io::IsTerminal;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;

const HELP: &str = "\
pitot: a Unix shell with a flight recorder for pipelines

usage: pitot                      interactive, or read commands from stdin
       pitot FILE [ARG]...        run a script
       pitot -c COMMANDS [NAME [ARG]...]

After a pipeline (recorded by default in an interactive shell):
  flight                          show what each stage did
  peek N                          print what stage N passed to stage N+1
  resume N | command ...          continue from there with new stages

environment: PITOT_FLIGHT=on|off|SIZE   PITOT_HISTORY=FILE
";

/// Where commands come from.
enum Input {
    Terminal(Box<LineEditor>),
    /// A script or a `-c` string, already in memory.
    Text(Bytes),
    Stdin,
}

impl Input {
    /// The next line with its newline, or `None` at the end.
    fn next_line(&mut self, sh: &mut Shell, continued: bool) -> Option<Bytes> {
        match self {
            Input::Terminal(editor) => {
                let prompt = if continued { "> " } else { "$ " };
                let path = sh.env.get(b"PATH").unwrap_or_default();
                match editor.read_line(prompt, path) {
                    Line::Text(line) => {
                        if !line.starts_with(' ') && !line.trim().is_empty() {
                            sh.history.push(line.clone());
                        }
                        Some([line.as_bytes(), b"\n"].concat())
                    }
                    Line::Interrupted => Some(Bytes::new()),
                    Line::Eof => None,
                }
            }
            Input::Text(text) => {
                let end = text.iter().position(|&c| c == b'\n');
                let rest = text.split_off(end.map_or(text.len(), |i| i + 1));
                let line = std::mem::replace(text, rest);
                (!line.is_empty()).then_some(line)
            }
            // One byte at a time: the commands being run share this input, and
            // reading ahead would take data meant for them.
            Input::Stdin => {
                let mut line = Bytes::new();
                let mut byte = [0];
                while read_byte(&mut byte) {
                    line.push(byte[0]);
                    if byte[0] == b'\n' {
                        break;
                    }
                }
                (!line.is_empty()).then_some(line)
            }
        }
    }
}

fn read_byte(byte: &mut [u8; 1]) -> bool {
    loop {
        match nix::unistd::read(std::io::stdin(), byte) {
            Err(nix::errno::Errno::EINTR) => {}
            result => return result == Ok(1),
        }
    }
}

impl Shell {
    fn run_input(&mut self, input: &mut Input) {
        let interactive = self.term.is_some();
        let mut source = Bytes::new();
        while self.exit.is_none() {
            if source.is_empty() {
                self.report_jobs();
            }
            let Some(line) = input.next_line(self, !source.is_empty()) else {
                if !source.is_empty() {
                    if let Err(e) = parser::parse(&source) {
                        warn(&e.to_string());
                    }
                    self.env.status = 2;
                    source.clear();
                } else if self.may_exit() {
                    break;
                }
                if interactive {
                    continue;
                }
                break;
            };
            if line.is_empty() {
                self.env.status = 130;
                source.clear();
                continue;
            }
            source.extend(line);
            match parser::parse(&source) {
                Err(SyntaxError::Incomplete(_)) => continue,
                Err(e) => {
                    warn(&e.to_string());
                    self.env.status = 2;
                    if !interactive {
                        break;
                    }
                }
                Ok(items) => {
                    self.private = source.starts_with(b" ");
                    sys::take_interrupt();
                    let warned = self.exit_warned;
                    self.run(&items);
                    if warned {
                        self.exit_warned = false;
                    }
                }
            }
            source.clear();
        }
    }

    /// Refuses the first attempt to leave stopped jobs behind.
    pub fn may_exit(&mut self) -> bool {
        let stopped = |j: &jobs::Job| matches!(j.state(), State::Stopped(_));
        if self.term.is_none() || self.exit_warned || !self.jobs.list.iter().any(stopped) {
            return true;
        }
        warn("there are stopped jobs (exit again to leave anyway)");
        self.exit_warned = true;
        false
    }

    /// The logical working directory: `$PWD` while it is right.
    pub fn cwd(&self) -> Bytes {
        let same = |a: &OsStr| {
            use std::os::unix::fs::MetadataExt;
            let id = |p: &OsStr| std::fs::metadata(p).ok().map(|m| (m.dev(), m.ino()));
            id(a).is_some() && id(a) == id(OsStr::new("."))
        };
        match self.env.get(b"PWD") {
            Some(pwd) if pwd.starts_with(b"/") && same(OsStr::from_bytes(pwd)) => pwd.to_vec(),
            _ => std::env::current_dir()
                .map_or_else(|_| b"/".to_vec(), |d| d.into_os_string().into_vec()),
        }
    }
}

fn main() {
    let args: Vec<Bytes> = std::env::args_os().map(OsStringExt::into_vec).collect();
    std::process::exit(run(args));
}

fn run(mut args: Vec<Bytes>) -> i32 {
    let mut input = Input::Stdin;
    match args.get(1).map(Vec::as_slice) {
        Some(b"--help") => {
            print!("{HELP}");
            return 0;
        }
        Some(b"--version") => {
            println!("pitot {}", env!("CARGO_PKG_VERSION"));
            return 0;
        }
        Some(b"-c") => {
            if args.len() < 3 {
                warn("-c needs an argument");
                return 2;
            }
            input = Input::Text(args.remove(2));
            args.remove(1);
            if args.len() > 1 {
                args.remove(0); // the next argument becomes $0
            }
        }
        Some(flag) if flag.starts_with(b"-") => {
            warn(&format!(
                "{}: unknown option",
                String::from_utf8_lossy(flag)
            ));
            return 2;
        }
        Some(script) => {
            match std::fs::read(OsStr::from_bytes(script)) {
                Ok(text) => input = Input::Text(text),
                Err(e) => {
                    warn(&format!("{}: {e}", String::from_utf8_lossy(script)));
                    return 127;
                }
            }
            args.remove(0);
        }
        None => {}
    }

    let mut sh = Shell::new(Env::from_process(args));
    let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    if interactive && matches!(input, Input::Stdin) {
        match start_interactive(&mut sh) {
            Ok(editor) => input = Input::Terminal(Box::new(editor)),
            Err(e) => {
                warn(&format!("cannot use the terminal: {e}"));
                return 1;
            }
        }
    }
    sh.flight.enabled = sh.term.is_some();
    match sh.env.get(b"PITOT_FLIGHT") {
        Some(b"on") => sh.flight.enabled = true,
        Some(b"off") => sh.flight.enabled = false,
        Some(size) => match flight::parse_size(&String::from_utf8_lossy(size)) {
            Some(limit) => sh.flight.limit = limit,
            None => warn("PITOT_FLIGHT: expected on, off or a size such as 64M"),
        },
        None => {}
    }
    sh.run_input(&mut input);
    sh.exit.unwrap_or(sh.env.status)
}

fn start_interactive(sh: &mut Shell) -> Result<LineEditor, Box<dyn std::error::Error>> {
    sh.term = Some(Terminal::acquire()?);
    let file = match (sh.env.get(b"PITOT_HISTORY"), sh.env.get(b"HOME")) {
        (Some(file), _) => Some(PathBuf::from(OsStr::from_bytes(file))),
        (None, Some(home)) => Some(PathBuf::from(OsStr::from_bytes(home)).join(".pitot_history")),
        _ => None,
    };
    let editor = LineEditor::new(file)?;
    sh.history = editor.past_lines();
    Ok(editor)
}
