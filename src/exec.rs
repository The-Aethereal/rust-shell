//! The executor: runs the syntax tree.

use crate::ast::{AndOr, Bytes, Command, Connector, Item, Pipeline, Redir, RedirKind};
use crate::env::Env;
use crate::flight::{self, Flight, OutputFile, Recording};
use crate::jobs::{Job, Jobs, Proc, State, signal_name};
use crate::redirect::Fds;
use crate::relay::{self, Ends, Relay};
use crate::{builtins, expand, sys};
use nix::errno::Errno;
use nix::sys::signal::{Signal, kill, killpg};
use nix::sys::termios::{SetArg, Termios, tcgetattr, tcsetattr};
use nix::unistd::{ForkResult, Pid, execve, getpgrp, setpgid, tcgetpgrp, tcsetpgrp};
use std::cell::RefCell;
use std::ffi::{CString, OsStr};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::rc::Rc;
use std::time::Instant;

pub struct Shell {
    pub env: Env,
    pub jobs: Jobs,
    pub flight: Flight,
    /// Set when job control is on, which is when the shell is interactive.
    pub term: Option<Terminal>,
    /// Set by `exit`.
    pub exit: Option<i32>,
    /// The current line started with a space: do not record it.
    pub private: bool,
    pub history: Vec<String>,
    /// The user was told about stopped jobs, so the next `exit` goes through.
    pub exit_warned: bool,
    /// This is a forked stage whose output goes to another stage.
    pub in_pipeline: bool,
}

/// The terminal and how the shell wants it configured.
pub struct Terminal {
    fd: OwnedFd,
    pgid: Pid,
    modes: Termios,
}

impl Terminal {
    /// Takes control of the terminal for an interactive shell.
    pub fn acquire() -> nix::Result<Terminal> {
        let fd = sys::internal_dup(std::io::stdin())?;
        // If started in the background, stop until brought to the foreground.
        while tcgetpgrp(&fd)? != getpgrp() {
            killpg(getpgrp(), Signal::SIGTTIN)?;
        }
        sys::install_shell_signals();
        // A session leader already leads its own group, and may not move.
        let _ = setpgid(Pid::from_raw(0), Pid::from_raw(0));
        let pgid = getpgrp();
        tcsetpgrp(&fd, pgid)?;
        let modes = tcgetattr(&fd)?;
        Ok(Terminal { fd, pgid, modes })
    }

    fn give_to(&self, pgid: Pid) {
        // Fails only if the whole group has already exited.
        let _ = tcsetpgrp(&self.fd, pgid);
    }

    /// Takes the terminal back after a job ends or stops, and returns the
    /// settings the job left behind.
    fn take_back(&mut self, state: State) -> Option<Termios> {
        let _ = tcsetpgrp(&self.fd, self.pgid);
        let left = tcgetattr(&self.fd).ok();
        if let (State::Exited(_), Some(modes)) = (state, &left) {
            // Changes made by a command that finished, such as stty, persist.
            self.modes = modes.clone();
        } else {
            // A stopped or killed program may have left the terminal raw.
            let _ = tcsetattr(&self.fd, SetArg::TCSADRAIN, &self.modes);
        }
        left
    }
}

struct Stage<'a> {
    argv: Vec<Bytes>,
    cmd: &'a Command,
}

pub fn warn(msg: &str) {
    Fds::default().error(msg);
}

impl Shell {
    pub fn new(env: Env) -> Shell {
        Shell {
            env,
            jobs: Jobs::default(),
            flight: Flight {
                enabled: false,
                limit: flight::DEFAULT_LIMIT,
                last: None,
            },
            term: None,
            exit: None,
            private: false,
            history: Vec::new(),
            exit_warned: false,
            in_pipeline: false,
        }
    }

    pub fn run(&mut self, items: &[Item]) {
        for item in items {
            if item.background {
                self.env.status = self.start_background(&item.list);
            } else {
                self.run_and_or(&item.list);
                // Ctrl-C abandons the rest of the line, not just one command.
                if self.term.is_some() && self.env.status == 128 + libc::SIGINT {
                    return;
                }
            }
            if self.exit.is_some() {
                return;
            }
        }
    }

    fn run_and_or(&mut self, list: &AndOr) {
        self.env.status = self.run_pipeline(&list.first);
        for (connector, pipeline) in &list.rest {
            if self.exit.is_some() {
                return;
            }
            if (*connector == Connector::And) == (self.env.status == 0) {
                self.env.status = self.run_pipeline(pipeline);
            }
        }
    }

    fn run_pipeline(&mut self, p: &Pipeline) -> i32 {
        let stages = self.expand(p);
        let status = match stages.as_slice() {
            [only] if only.argv.is_empty() || builtins::find(&only.argv[0]).is_some() => {
                self.run_in_shell(only)
            }
            _ => match self.launch(&stages, &p.text, false) {
                Ok(id) => self.wait_foreground(id),
                Err(status) => status,
            },
        };
        if p.negated {
            i32::from(status == 0)
        } else {
            status
        }
    }

    fn expand<'a>(&self, p: &'a Pipeline) -> Vec<Stage<'a>> {
        let expand = |cmd: &'a Command| Stage {
            argv: expand::fields(&self.env, &cmd.words),
            cmd,
        };
        p.commands.iter().map(expand).collect()
    }

    /// Runs a builtin, or a command with only assignments and redirections,
    /// in the shell process itself.
    fn run_in_shell(&mut self, stage: &Stage) -> i32 {
        let fds = match Fds::open(&self.env, &stage.cmd.redirs) {
            Ok(fds) => fds,
            Err(msg) => {
                warn(&msg);
                return 1;
            }
        };
        let Some(name) = stage.argv.first() else {
            self.assign(stage.cmd, false);
            return 0;
        };
        let names = stage.cmd.assigns.iter().map(|(name, _)| name);
        let saved: Vec<_> = names.map(|n| (n, self.env.save(n))).collect();
        self.assign(stage.cmd, true);
        let status = builtins::run(self, &stage.argv, &fds);
        // POSIX: assignments before a special builtin stay in effect.
        if !builtins::is_special(name) {
            for (name, var) in saved {
                self.env.restore(name, var);
            }
        }
        status
    }

    fn assign(&mut self, cmd: &Command, export: bool) {
        for (name, value) in &cmd.assigns {
            let value = expand::single(&self.env, value);
            self.env.set(name, value);
            if export {
                self.env.export(name);
            }
        }
    }

    fn start_background(&mut self, list: &AndOr) -> i32 {
        let started = if list.rest.is_empty() && !list.first.negated {
            let stages = self.expand(&list.first);
            self.launch(&stages, &list.text, true)
        } else {
            self.launch_list(list)
        };
        let id = match started {
            Ok(id) => id,
            Err(status) => return status,
        };
        if let Some(job) = self.jobs.get(id)
            && let Some(last) = job.procs.last()
        {
            self.env.last_background = Some(last.pid.as_raw());
            if self.term.is_some() {
                let line = format!("[{id}] {}\n", last.pid);
                let _ = Fds::default().write(2, line.as_bytes());
            }
        }
        0
    }

    /// Runs `a && b &` in a forked copy of the shell.
    fn launch_list(&mut self, list: &AndOr) -> Result<usize, i32> {
        let started = Instant::now();
        match sys::fork() {
            Ok(ForkResult::Child) => {
                self.enter_child(None, true);
                self.run_and_or(list);
                sys::exit_now(self.exit.unwrap_or(self.env.status))
            }
            Ok(ForkResult::Parent { child }) => {
                let pgid = self.join_group(child, None);
                let procs = vec![Proc::new(child, started)];
                Ok(self.jobs.add(Job::new(list.text.clone(), pgid, procs)))
            }
            Err(e) => Err(cannot_start(e)),
        }
    }

    /// Forks one child per stage and enters them in the job table.
    fn launch(&mut self, stages: &[Stage], text: &str, background: bool) -> Result<usize, i32> {
        let epoch = Instant::now();
        let base = self.resume_base(stages).map_err(|msg| {
            warn(&msg);
            2
        })?;
        let output = output_file(&self.env, stages);
        let (mut ends, relay) = self.connect(stages, !base.is_empty(), epoch)?;

        let mut pgid = None;
        let mut procs: Vec<Proc> = Vec::new();
        for (i, stage) in stages.iter().enumerate() {
            let started = Instant::now();
            match sys::fork() {
                Ok(ForkResult::Child) => {
                    let mine = std::mem::take(&mut ends[i]);
                    // The other stages' pipe ends must not stay open here: a
                    // copy of a write end would hide end-of-file from its
                    // reader.
                    drop(ends);
                    drop(relay);
                    self.enter_child(pgid, background);
                    self.run_stage(stage, mine)
                }
                Ok(ForkResult::Parent { child }) => {
                    pgid = self.join_group(child, pgid);
                    procs.push(Proc::new(child, started));
                    ends[i] = Ends::default(); // the same reason, in the shell
                }
                Err(e) => {
                    for p in &procs {
                        let _ = kill(p.pid, Signal::SIGKILL);
                    }
                    return Err(cannot_start(e));
                }
            }
        }

        let recording = relay.map(|relay| {
            let texts = stages.iter().map(|s| s.cmd.text.clone()).collect();
            let rec = Recording::new(epoch, base, texts, procs.clone(), relay, output);
            Rc::new(RefCell::new(rec))
        });
        if recording.is_some() {
            self.flight.last.clone_from(&recording);
        }
        let mut job = Job::new(text.to_string(), pgid, procs);
        job.recording = recording;
        Ok(self.jobs.add(job))
    }

    /// Creates the pipes between the stages, through a relay if the pipeline
    /// is to be recorded.
    fn connect(
        &self,
        stages: &[Stage],
        resumed: bool,
        epoch: Instant,
    ) -> Result<(Vec<Ends>, Option<Relay>), i32> {
        let looks_back = matches!(
            stages[0].argv.first().map(Vec::as_slice),
            Some(b"peek" | b"flight")
        );
        if self.flight.enabled && !self.private && stages.len() > 1 && !looks_back {
            let mut limits = vec![self.flight.limit; stages.len() - 1];
            if resumed {
                limits[0] = 0; // this data is already in the reused capture
            }
            match Relay::start(&limits, epoch) {
                Ok((ends, relay)) => return Ok((ends, Some(relay))),
                Err(e) => warn(&format!("flight: not recording: {e}")),
            }
        }
        let ends = relay::plain_pipes(stages.len()).map_err(cannot_start)?;
        Ok((ends, None))
    }

    /// For `resume N | ...`, the stages up to N of the last recording.
    fn resume_base(&self, stages: &[Stage]) -> Result<Vec<flight::Stage>, String> {
        let is_resume = |s: &Stage| s.argv.first().is_some_and(|a| a == b"resume");
        if stages.iter().skip(1).any(is_resume) {
            return Err("resume: must be the first stage of a pipeline".into());
        }
        if !is_resume(&stages[0]) || stages.len() == 1 {
            return Ok(Vec::new());
        }
        builtins::resume_source(self, &stages[0].argv)
    }

    /// Puts a child in its job's process group. Parent and child both do this,
    /// because either may run first and both depend on the result.
    fn join_group(&self, child: Pid, pgid: Option<Pid>) -> Option<Pid> {
        self.term.as_ref()?;
        let group = pgid.unwrap_or(child);
        // Fails harmlessly if the child has already called exec or exited.
        let _ = setpgid(child, group);
        Some(group)
    }

    /// Turns a freshly forked child into a non-interactive subshell.
    fn enter_child(&mut self, pgid: Option<Pid>, background: bool) {
        let job_control = self.term.is_some();
        if let Some(term) = self.term.take() {
            let me = nix::unistd::getpid();
            let _ = setpgid(me, pgid.unwrap_or(me));
            if !background {
                // Done here as well as in the parent, so that the command
                // cannot read the terminal before it owns it. SIGTTOU is
                // still ignored, or this call would stop the child.
                term.give_to(getpgrp());
            }
        }
        sys::reset_signals(job_control);
        if background && !job_control {
            // POSIX: with no job control to protect them, background commands
            // ignore the keyboard's signals and do not compete for its input.
            sys::ignore(Signal::SIGINT);
            sys::ignore(Signal::SIGQUIT);
            if let Ok(null) = std::fs::File::open("/dev/null") {
                let _ = sys::dup_onto(null, 0);
            }
        }
        self.flight.enabled = false;
    }

    /// Runs one pipeline stage in its own process.
    fn run_stage(&mut self, stage: &Stage, ends: Ends) -> ! {
        let mut ready = Ok(());
        for (fd, target) in [(&ends.stdin, 0), (&ends.stdout, 1)] {
            if let Some(fd) = fd {
                ready = ready.and_then(|()| sys::dup_onto(fd, target));
            }
        }
        self.in_pipeline = ends.stdout.is_some();
        drop(ends);
        let ready = ready
            .map_err(|e| e.desc().to_string())
            .and_then(|()| Fds::open(&self.env, &stage.cmd.redirs))
            .and_then(|fds| fds.apply().map_err(|e| e.desc().to_string()));
        if let Err(msg) = ready {
            warn(&msg);
            sys::exit_now(1);
        }
        self.assign(stage.cmd, true);
        let Some(name) = stage.argv.first() else {
            sys::exit_now(0)
        };
        if builtins::find(name).is_some() {
            let status = builtins::run(self, &stage.argv, &Fds::default());
            sys::exit_now(self.exit.unwrap_or(status));
        }
        exec(&self.env, &stage.argv)
    }

    /// Waits until a job ends or stops, then takes the terminal back.
    pub fn wait_foreground(&mut self, id: usize) -> i32 {
        if let (Some(term), Some(job)) = (&self.term, self.jobs.get(id))
            && let Some(pgid) = job.pgid
        {
            term.give_to(pgid);
        }
        let mut state = State::Exited(127);
        while let Some(job) = self.jobs.get(id) {
            state = job.state();
            if state != State::Running {
                break;
            }
            match self.jobs.collect(true, self.term.is_some()) {
                Ok(_) | Err(Errno::EINTR) => {}
                Err(_) => break, // no children left to wait for
            }
        }
        let left = self.term.as_mut().and_then(|t| t.take_back(state));
        if let State::Stopped(_) = state {
            self.jobs.touch(id);
            if let Some(job) = self.jobs.get_mut(id) {
                job.modes = left;
                job.news = false;
            }
            if let Some(job) = self.jobs.get(id) {
                let line = format!("\n{}", self.jobs.describe(job, false));
                let _ = Fds::default().write(2, line.as_bytes());
            }
        } else if let Some(job) = self.jobs.remove(id) {
            self.explain_death(&job, state);
        }
        state.code()
    }

    fn explain_death(&self, job: &Job, state: State) {
        match state {
            State::Killed(libc::SIGINT) if self.term.is_some() => {
                let _ = Fds::default().write(2, b"\n"); // move past the `^C`
            }
            State::Killed(sig) if sig != libc::SIGINT && sig != libc::SIGPIPE => {
                warn(&format!("{}: killed by {}", job.text, signal_name(sig)));
            }
            _ => {}
        }
    }

    /// Continues a stopped job, in the foreground or the background.
    pub fn continue_job(&mut self, id: usize, foreground: bool) -> i32 {
        let Some(job) = self.jobs.get_mut(id) else {
            return 1;
        };
        job.mark_continued();
        let (pgid, modes) = (job.pgid, job.modes.take());
        self.jobs.touch(id);
        let Some(pgid) = pgid else { return 1 };
        if foreground && let Some(term) = &self.term {
            // The order matters: a full-screen program must find the terminal
            // configured and its own before it wakes up.
            if let Some(modes) = modes {
                let _ = tcsetattr(&term.fd, SetArg::TCSADRAIN, &modes);
            }
            term.give_to(pgid);
        }
        let _ = killpg(pgid, Signal::SIGCONT);
        if foreground {
            self.wait_foreground(id)
        } else {
            0
        }
    }

    /// Reaps finished background children and, in an interactive shell, says
    /// what changed. Called before each prompt.
    pub fn report_jobs(&mut self) {
        while self.jobs.collect(false, self.term.is_some()) == Ok(true) {}
        if self.term.is_none() {
            return; // finished jobs stay in the table for `wait`
        }
        let news: Vec<&Job> = self.jobs.list.iter().filter(|j| j.news).collect();
        for job in news {
            let line = self.jobs.describe(job, false);
            let _ = Fds::default().write(2, line.as_bytes());
        }
        self.jobs.forget_reported();
    }
}

fn cannot_start(e: Errno) -> i32 {
    warn(&format!("cannot start the command: {}", e.desc()));
    126
}

/// If the last stage's standard output is redirected to a regular file, notes
/// the file so that the bytes written can be reported.
fn output_file(env: &Env, stages: &[Stage]) -> Option<OutputFile> {
    let redirs = &stages.last()?.cmd.redirs;
    let last: &Redir = redirs.iter().rfind(|r| r.fd == 1)?;
    let target = expand::single(env, &last.target);
    let path = std::path::absolute(OsStr::from_bytes(&target)).ok()?;
    let meta = std::fs::metadata(&path).ok();
    if last.kind == RedirKind::Dup || meta.as_ref().is_some_and(|m| !m.is_file()) {
        return None;
    }
    let size_before = match last.kind {
        RedirKind::Append => meta.map_or(0, |m| m.len()),
        _ => 0,
    };
    Some(OutputFile { path, size_before })
}

/// Finds a command in `PATH`. A file that exists but may not be executed gives
/// EACCES, so that the caller can tell 126 from 127.
pub fn find_command(env: &Env, name: &[u8]) -> Result<Bytes, Errno> {
    if name.contains(&b'/') {
        return is_executable(name).map(|()| name.to_vec());
    }
    let mut error = Errno::ENOENT;
    let path = env.get(b"PATH").unwrap_or(b"/usr/bin:/bin");
    for dir in path.split(|&c| c == b':') {
        let dir = if dir.is_empty() { b"." } else { dir };
        let full = [dir, b"/", name].concat();
        match is_executable(&full) {
            Ok(()) if !name.is_empty() => return Ok(full),
            Err(Errno::EACCES) => error = Errno::EACCES,
            _ => {}
        }
    }
    Err(error)
}

fn is_executable(path: &[u8]) -> Result<(), Errno> {
    let meta = std::fs::metadata(Path::new(OsStr::from_bytes(path)))
        .map_err(|e| Errno::from_raw(e.raw_os_error().unwrap_or(libc::ENOENT)))?;
    if meta.is_file() && meta.permissions().mode() & 0o111 != 0 {
        Ok(())
    } else {
        Err(Errno::EACCES)
    }
}

/// Replaces this process with an external command.
fn exec(env: &Env, argv: &[Bytes]) -> ! {
    let name = String::from_utf8_lossy(&argv[0]);
    let path = match find_command(env, &argv[0]) {
        Ok(path) => path,
        Err(Errno::ENOENT) if !argv[0].contains(&b'/') => {
            warn(&format!("{name}: command not found"));
            sys::exit_now(127)
        }
        Err(e) => {
            warn(&format!("{name}: {}", e.desc()));
            sys::exit_now(if e == Errno::EACCES { 126 } else { 127 })
        }
    };
    let c = |s: &Bytes| CString::new(s.as_slice()).unwrap_or_default();
    let mut args: Vec<CString> = argv.iter().map(c).collect();
    let envp = env.envp();
    let mut error = execve(&c(&path), &args, &envp).unwrap_err();
    if error == Errno::ENOEXEC {
        // POSIX: a file with no `#!` line is a script for sh.
        args[0] = c(&path);
        args.insert(0, c"sh".into());
        error = execve(c"/bin/sh", &args, &envp).unwrap_err();
    }
    warn(&format!("{name}: {}", error.desc()));
    sys::exit_now(126)
}
