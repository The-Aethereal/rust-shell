//! The executor: runs the syntax tree.

use crate::ast::{AndOr, Bytes, Command, Connector, Item, Pipeline, Redir, RedirKind};
use crate::env::Env;
use crate::flight::{self, Flight, OutputFile, Recording};
use crate::jobs::{Job, Jobs, Proc, State, signal_name};
use crate::redirect::Fds;
use crate::relay::{Ends, Plumbing, Relay};
use crate::sys::{self, Blocked};
use crate::{builtins, expand};
use nix::errno::Errno;
use nix::sys::signal::{Signal, kill, killpg};
use nix::sys::termios::{SetArg, Termios, tcgetattr, tcsetattr};
use nix::unistd::{
    AccessFlags, ForkResult, Pid, access, execve, getpgrp, setpgid, tcgetpgrp, tcsetpgrp,
};
use std::cell::RefCell;
use std::ffi::{CString, OsStr};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::rc::Rc;
use std::time::Instant;

pub struct Shell {
    pub env: Env,
    pub jobs: Jobs,
    pub flight: Flight,
    /// Commands come from a terminal, so there are prompts and job reports.
    pub interactive: bool,
    /// Set when job control is on. An interactive shell normally has it.
    pub term: Option<Terminal>,
    /// Set by `exit`.
    pub exit: Option<i32>,
    /// The current line started with a space: do not record it.
    pub private: bool,
    /// This is a forked copy of the shell. It does not record, because its
    /// recordings would be gone when it ends.
    pub subshell: bool,
    pub history: Vec<String>,
    /// The user was told about stopped jobs, so the next `exit` goes through.
    pub exit_warned: bool,
    /// This is a forked stage whose output goes to another stage.
    pub in_pipeline: bool,
    /// How many `.` and `eval` commands are being run inside each other.
    pub nesting: usize,
    /// Something was refused, so the rest of the line must not run.
    pub abandoned: bool,
    /// Set by a special builtin that failed. That ends a script, unless the
    /// builtin was run by `command`.
    pub special_failed: bool,
    /// The script or line is ending because of such a failure.
    pub ending_by_failure: bool,
}

/// The terminal and how the shell wants it configured.
pub struct Terminal {
    fd: OwnedFd,
    pgid: Pid,
    /// The group that had the terminal before, which gets it back on exit.
    previous: Pid,
    modes: Termios,
}

impl Terminal {
    /// Takes control of the terminal for an interactive shell.
    pub fn acquire() -> nix::Result<Terminal> {
        let fd = sys::internal_dup(std::io::stdin())?;
        let previous = getpgrp();
        // If started in the background, stop until brought to the foreground.
        // The kernel discards the stop if nobody could continue the shell, and
        // then trying again would loop forever.
        sys::set_default(Signal::SIGTTIN);
        for _ in 0..10 {
            if tcgetpgrp(&fd)? == previous {
                break;
            }
            killpg(previous, Signal::SIGTTIN)?;
        }
        sys::ignore(Signal::SIGTTIN);
        if tcgetpgrp(&fd)? != previous {
            return Err(Errno::ENOTTY);
        }
        // A session leader already leads its own group, and may not move.
        let _ = setpgid(Pid::from_raw(0), Pid::from_raw(0));
        let pgid = getpgrp();
        tcsetpgrp(&fd, pgid)?;
        let modes = tcgetattr(&fd)?;
        Ok(Terminal {
            fd,
            pgid,
            previous,
            modes,
        })
    }

    /// Gives the terminal back to whoever started the shell. A caller without
    /// job control, such as a script, would not take it back itself.
    pub fn release(&self) {
        let _ = tcsetpgrp(&self.fd, self.previous);
    }

    /// Hands the terminal from the shell to a job. Every stage does this for its
    /// job, and the shell as well, so all but the first are late. By then a stage
    /// that is a shell itself, as in `bash | tee log`, may have given the
    /// terminal to a job of its own, and should not lose it again. Between the
    /// two calls that could still happen, but no system call does both.
    fn give_to(&self, pgid: Pid) {
        if tcgetpgrp(&self.fd) == Ok(self.pgid) {
            // Fails only if the whole group has already exited.
            let _ = tcsetpgrp(&self.fd, pgid);
        }
    }

    /// Takes the terminal back after a job ends or stops, and returns the
    /// settings the job left behind.
    fn take_back(&mut self, state: State) -> Option<Termios> {
        let _ = tcsetpgrp(&self.fd, self.pgid);
        sys::set_blocking(&self.fd);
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
    /// It was written as `command NAME ...`, which makes a special builtin an
    /// ordinary one.
    by_command: bool,
}

impl Stage<'_> {
    fn is_special(&self) -> bool {
        !self.by_command && self.argv.first().is_some_and(|n| builtins::is_special(n))
    }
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
                skipped: false,
            },
            interactive: false,
            term: None,
            exit: None,
            private: false,
            subshell: false,
            history: Vec::new(),
            exit_warned: false,
            in_pipeline: false,
            nesting: 0,
            abandoned: false,
            special_failed: false,
            ending_by_failure: false,
        }
    }

    pub fn run(&mut self, items: &[Item]) {
        for item in items {
            if item.background {
                self.env.status = self.start_background(&item.list);
            } else {
                self.run_and_or(&item.list);
            }
            if self.must_stop() {
                return;
            }
        }
    }

    /// Ends a script after an error that leaves the rest without a meaning. At a
    /// prompt it only ends the line: after `$x -e; rm -r build` failed to turn on
    /// `-e`, the user must be able to decide.
    pub fn give_up(&mut self) {
        if self.interactive {
            self.abandoned = true;
        } else {
            self.exit = Some(2);
        }
    }

    /// After `exit`, after something was refused, or after Ctrl-C, which abandons
    /// the whole line and not just the command that was running.
    pub fn must_stop(&mut self) -> bool {
        if self.interactive && sys::interrupted() {
            self.env.status = 128 + libc::SIGINT;
            return true;
        }
        self.exit.is_some() || self.abandoned
    }

    fn run_and_or(&mut self, list: &AndOr) {
        self.env.status = self.run_pipeline(&list.first);
        for (connector, pipeline) in &list.rest {
            if self.must_stop() {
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
            [only] if only.argv.is_empty() || builtins::handles(&self.env, &only.argv) => {
                self.run_in_shell(only)
            }
            _ => match self.launch(&stages, &p.text, false) {
                Ok(id) => self.wait_foreground(id),
                Err(status) => status,
            },
        };
        // Something that was refused is not a success, even with a `!`.
        if p.negated && !self.abandoned && !self.ending_by_failure {
            i32::from(status == 0)
        } else {
            status
        }
    }

    fn expand<'a>(&self, p: &'a Pipeline) -> Vec<Stage<'a>> {
        let expand = |cmd: &'a Command| {
            let mut argv = expand::command(&self.env, &cmd.words);
            let mut by_command = false;
            while argv.len() > 1 && argv[0] == b"command" {
                let skip = if argv[1] == b"--" && argv.len() > 2 {
                    2
                } else if argv[1].starts_with(b"-") {
                    break; // an option, for the builtin
                } else {
                    1
                };
                argv.drain(..skip);
                by_command = true;
            }
            Stage {
                argv,
                cmd,
                by_command,
            }
        };
        p.commands.iter().map(expand).collect()
    }

    /// Runs a builtin, or a command with only assignments and redirections,
    /// in the shell process itself.
    fn run_in_shell(&mut self, stage: &Stage) -> i32 {
        let first = stage.argv.first();
        if !stage.cmd.redirs.is_empty()
            && let Some(name) = first.filter(|n| builtins::runs_text(n))
        {
            // The shell's own descriptors never change, so there is no way to
            // redirect the commands in the text. Said before a file is emptied.
            let name = String::from_utf8_lossy(name);
            warn(&format!("{name}: cannot be redirected here"));
            self.give_up();
            return 2;
        }
        let Some(fds) = Fds::open(&self.env, &stage.cmd.redirs) else {
            // POSIX: for a special builtin this error ends a script.
            if stage.is_special() {
                self.ending_by_failure = true;
                self.give_up();
                return 2;
            }
            return 1;
        };
        if first.is_none() {
            self.assign(stage.cmd, false);
            return 0;
        }
        let names = stage.cmd.assigns.iter().map(|(name, _)| name);
        let saved: Vec<_> = names.map(|n| (n, self.env.save(n))).collect();
        self.assign(stage.cmd, true);
        let status = builtins::run(self, &stage.argv, &fds);
        if std::mem::take(&mut self.special_failed) && stage.is_special() {
            self.ending_by_failure = true;
            self.give_up();
        }
        if stage.by_command && std::mem::take(&mut self.ending_by_failure) {
            // It failed in a file or string that `command` runs, and ends there.
            self.exit = None;
            self.abandoned = false;
        }
        // POSIX: assignments before a special builtin stay in effect.
        if !stage.is_special() {
            for (name, var) in saved {
                self.env.restore(name, var);
            }
        }
        status
    }

    fn assign(&mut self, cmd: &Command, export: bool) {
        for (name, value) in &cmd.assigns {
            let value = expand::assigned(&self.env, value);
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
            if self.interactive {
                let line = format!("[{id}] {}\n", last.pid);
                let _ = Fds::default().write(2, line.as_bytes());
            }
        }
        0
    }

    /// Runs `a && b &` in a forked copy of the shell.
    fn launch_list(&mut self, list: &AndOr) -> Result<usize, i32> {
        let started = Instant::now();
        let blocked = Blocked::around_fork();
        match sys::fork() {
            Ok(ForkResult::Child) => {
                self.enter_child(None, true, blocked);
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
        // The parser has refused those that it could see. The others come from
        // variables.
        let mut names = stages.iter().filter_map(|s| s.argv.first());
        if let Some(name) = names.find(|n| builtins::is_missing(n)) {
            warn(&builtins::refusal(name));
            self.give_up();
            return Err(2);
        }
        let epoch = Instant::now();
        let base = self.resume_base(stages).map_err(|msg| {
            warn(&msg);
            2
        })?;
        let output = output_file(&self.env, stages);
        let (mut plumbing, relay) = self.connect(stages, !base.is_empty(), epoch);

        let blocked = Blocked::around_fork();
        let mut pgid = None;
        let mut procs: Vec<Proc> = Vec::new();
        for (i, stage) in stages.iter().enumerate() {
            let started = Instant::now();
            let forked = plumbing
                .next(i + 1 == stages.len())
                .and_then(|ends| Ok((sys::fork()?, ends)));
            match forked {
                Ok((ForkResult::Child, ends)) => {
                    // The other stages' pipe ends must not stay open here: a
                    // copy of a write end would hide end-of-file from its
                    // reader. The parent drops its copies for the same reason,
                    // `ends` at the end of each iteration.
                    drop(plumbing);
                    drop(relay);
                    self.enter_child(pgid, background, blocked);
                    self.run_stage(stage, ends)
                }
                Ok((ForkResult::Parent { child }, _)) => {
                    pgid = self.join_group(child, pgid);
                    procs.push(Proc::new(child, started));
                }
                Err(e) => {
                    let status = cannot_start(e);
                    self.abandon(Job::new(text.to_string(), pgid, procs));
                    return Err(status);
                }
            }
        }
        drop(blocked);
        if self.subshell && stages.len() > 1 && !looks_back(&stages[0]) {
            // `flight` must not show an older pipeline in place of this one. Only
            // now, because the pipeline may begin with `resume`, which may also
            // be used again.
            self.flight.skipped = true;
            if !is_resume(&stages[0]) {
                self.flight.last = None;
            }
        }

        let relay_pid = relay.as_ref().map(|r| r.pid);
        let recording = relay.map(|relay| {
            let texts = stages.iter().map(|s| s.cmd.text.clone()).collect();
            let rec = Recording::new(epoch, base, texts, procs.clone(), relay, output);
            Rc::new(RefCell::new(rec))
        });
        if recording.is_some() {
            self.flight.last.clone_from(&recording);
        }
        let mut job = Job::new(text.to_string(), pgid, procs);
        job.relay = relay_pid;
        job.recording = recording;
        Ok(self.jobs.add(job))
    }

    /// Cleans up after a pipeline that could only be started in part.
    fn abandon(&mut self, job: Job) {
        for p in &job.procs {
            let _ = kill(p.pid, Signal::SIGKILL);
        }
        let id = self.jobs.add(job);
        // Reap them before taking the terminal back. Until it is dead, the
        // first stage may still be about to claim the terminal for itself.
        while self.jobs.get(id).is_some_and(|j| !j.state().is_done()) {
            match self.jobs.collect(true, self.term.is_some()) {
                Ok(_) | Err(Errno::EINTR) => {}
                Err(_) => break,
            }
        }
        self.jobs.remove(id);
        if let Some(term) = &mut self.term {
            term.take_back(State::Killed(libc::SIGKILL));
        }
    }

    /// Creates the pipes between the stages, through a relay if the pipeline
    /// is to be recorded.
    fn connect(
        &self,
        stages: &[Stage],
        resumed: bool,
        epoch: Instant,
    ) -> (Plumbing, Option<Relay>) {
        let wanted = self.flight.enabled && !self.private && !self.subshell;
        if wanted && stages.len() > 1 && !looks_back(&stages[0]) {
            let mut limits = vec![self.flight.limit; stages.len() - 1];
            if resumed {
                limits[0] = 0; // this data is already in the reused capture
            }
            match Relay::start(&limits, epoch) {
                Ok((plumbing, relay)) => return (plumbing, Some(relay)),
                Err(e) => warn(&format!("flight: not recording: {e}")),
            }
        }
        (Plumbing::direct(), None)
    }

    /// For `resume N | ...`, the stages up to N of the last recording.
    fn resume_base(&mut self, stages: &[Stage]) -> Result<Vec<flight::Stage>, String> {
        if stages.iter().skip(1).any(is_resume) {
            return Err("resume: must be the first stage of a pipeline".into());
        }
        if !is_resume(&stages[0]) || stages.len() == 1 {
            return Ok(Vec::new());
        }
        builtins::resume_source(self, &stages[0].argv[1..])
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

    /// Turns a freshly forked child into a non-interactive subshell. The order
    /// of the steps matters.
    fn enter_child(&mut self, pgid: Option<Pid>, background: bool, blocked: Blocked) {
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
        sys::reset_signals(self.interactive);
        // A Ctrl-C that arrived since the fork takes effect here.
        drop(blocked);
        self.interactive = false;
        if background && !job_control {
            // POSIX: with no job control to protect them, background commands
            // ignore the keyboard's signals and do not compete for its input.
            sys::ignore(Signal::SIGINT);
            sys::ignore(Signal::SIGQUIT);
            if let Ok(null) = std::fs::File::open("/dev/null") {
                let _ = sys::dup_onto(null, 0);
            }
        }
        self.subshell = true;
    }

    /// Runs one pipeline stage in its own process.
    fn run_stage(&mut self, stage: &Stage, ends: Ends) -> ! {
        let pipes = [(&ends.stdin, 0), (&ends.stdout, 1)];
        let piped = pipes.into_iter().try_for_each(|(fd, target)| match fd {
            Some(fd) => sys::dup_onto(fd, target),
            None => Ok(()),
        });
        self.in_pipeline = ends.stdout.is_some();
        drop(ends);
        let ready = piped.and_then(|()| match Fds::open(&self.env, &stage.cmd.redirs) {
            Some(fds) => fds.apply(),
            None => sys::exit_now(1), // already explained
        });
        if let Err(e) = ready {
            warn(&sys::reason(e));
            sys::exit_now(1);
        }
        self.assign(stage.cmd, true);
        if stage.argv.is_empty() {
            sys::exit_now(0)
        }
        if builtins::handles(&self.env, &stage.argv) {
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
                Err(_) => {
                    state = State::Exited(127); // no child left to wait for
                    break;
                }
            }
        }
        if let Some(job) = self.jobs.get(id)
            && self.interactive
            && job
                .procs
                .iter()
                .any(|p| p.state == State::Killed(libc::SIGINT))
        {
            // The terminal sent the signal to the job's group, not to the shell.
            sys::set_interrupted(true);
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
            return self.final_status(&job, state);
        }
        state.code()
    }

    /// The status of a finished job. If its relay did not end normally, the
    /// stages saw an early end-of-file that looks just like a real one, so
    /// their success means nothing.
    pub fn final_status(&mut self, job: &Job, state: State) -> i32 {
        let relay_failed = match (job.relay, &job.recording) {
            // Normally it ends just before the last stage does.
            (Some(pid), Some(rec)) if rec.borrow().relay_ended(50) => self.jobs.reap_relay(pid),
            _ => false,
        };
        if relay_failed {
            warn("flight: the recorder was killed, so the pipeline's data was cut short");
            return state.code().max(1);
        }
        state.code()
    }

    fn explain_death(&self, job: &Job, state: State) {
        match state {
            State::Killed(libc::SIGINT) if self.interactive => {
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
        let pgid = job.pgid;
        // Kept while in the background, for a later `fg`.
        let modes = job.modes.take_if(|_| foreground);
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
        if !self.interactive {
            return; // finished jobs stay in the table for `wait`
        }
        let news: Vec<&Job> = self.jobs.list.iter().filter(|j| j.news).collect();
        for job in news {
            let line = self.jobs.describe(job, false);
            let _ = Fds::default().write(2, line.as_bytes());
        }
        self.forget_reported();
    }

    /// Nobody will ask for the status of these jobs any more, so this is the
    /// last chance to say that one of them lost data.
    pub fn forget_reported(&mut self) {
        for job in self.jobs.take_reported() {
            self.final_status(&job, job.state());
        }
    }
}

fn is_resume(stage: &Stage) -> bool {
    stage.argv.first().is_some_and(|a| a == b"resume")
}

/// These show the last recording and do not replace it.
fn looks_back(stage: &Stage) -> bool {
    let name = stage.argv.first().map(Vec::as_slice);
    matches!(name, Some(b"peek" | b"flight"))
}

fn cannot_start(e: Errno) -> i32 {
    warn(&format!("cannot start the command: {}", sys::reason(e)));
    126
}

/// Notes the file that the last stage's output goes to, if there is one, so
/// that the bytes written can be reported.
fn output_file(env: &Env, stages: &[Stage]) -> Option<OutputFile> {
    let redirs = &stages.last()?.cmd.redirs;
    let last: &Redir = redirs.iter().rfind(|r| r.fd == 1)?;
    if !matches!(last.kind, RedirKind::Write | RedirKind::Append) {
        return None;
    }
    let target = expand::single(env, &last.target);
    let path = std::path::absolute(OsStr::from_bytes(&target)).ok()?;
    Some(OutputFile::new(path, last.kind == RedirKind::Append))
}

/// Finds a command in `PATH`. A file that exists but may not be executed gives
/// EACCES, so that the caller can tell 126 from 127.
pub fn find_command(env: &Env, name: &[u8]) -> Result<Bytes, Errno> {
    if builtins::is_missing(name) {
        return Err(Errno::ENOENT); // whatever macOS has in its place
    }
    if name.contains(&b'/') {
        return check_executable(name).map(|()| name.to_vec());
    }
    let mut error = Errno::ENOENT;
    let path = env.get(b"PATH").unwrap_or(b"/usr/bin:/bin");
    for dir in path.split(|&c| c == b':').filter(|_| !name.is_empty()) {
        let dir = if dir.is_empty() { b"." } else { dir };
        let full = [dir, b"/", name].concat();
        match check_executable(&full) {
            Ok(()) => return Ok(full),
            Err(Errno::EACCES) if Path::new(OsStr::from_bytes(&full)).is_file() => {
                error = Errno::EACCES;
            }
            Err(_) => {}
        }
    }
    Err(error)
}

fn check_executable(path: &[u8]) -> Result<(), Errno> {
    let path = Path::new(OsStr::from_bytes(path));
    access(path, AccessFlags::X_OK)?;
    if path.is_dir() {
        return Err(Errno::EACCES); // for a directory, X_OK means searchable
    }
    Ok(())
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
            warn(&format!("{name}: {}", sys::reason(e)));
            sys::exit_now(not_run(e))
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
    warn(&format!("{name}: {}", sys::reason(error)));
    sys::exit_now(not_run(error)) // ENOENT here: the `#!` interpreter is missing
}

/// POSIX: 127 if there was nothing to run, 126 if it could not be run.
fn not_run(e: Errno) -> i32 {
    if matches!(e, Errno::ENOENT | Errno::ENOTDIR) {
        127
    } else {
        126
    }
}
