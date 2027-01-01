//! The job table: what the shell knows about its children.

use crate::flight::Recording;
use crate::sys;
use nix::errno::Errno;
use nix::sys::signal::Signal;
use nix::sys::termios::Termios;
use nix::sys::wait::WaitPidFlag;
use nix::unistd::Pid;
use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum State {
    Running,
    Stopped(i32),
    Exited(i32),
    Killed(i32),
}

impl State {
    fn from_wait_status(raw: i32) -> State {
        if libc::WIFEXITED(raw) {
            State::Exited(libc::WEXITSTATUS(raw))
        } else if libc::WIFSIGNALED(raw) {
            State::Killed(libc::WTERMSIG(raw))
        } else if libc::WIFSTOPPED(raw) {
            State::Stopped(libc::WSTOPSIG(raw))
        } else {
            State::Running // continued
        }
    }

    /// The value of `$?`: signals are reported as 128 plus their number.
    pub fn code(self) -> i32 {
        match self {
            State::Running => 0,
            State::Exited(code) => code,
            State::Stopped(sig) | State::Killed(sig) => 128 + sig,
        }
    }

    pub fn is_done(self) -> bool {
        matches!(self, State::Exited(_) | State::Killed(_))
    }
}

pub fn signal_name(sig: i32) -> String {
    Signal::try_from(sig).map_or_else(|_| format!("signal {sig}"), |s| s.as_str().to_string())
}

#[derive(Debug, Clone)]
pub struct Proc {
    pub pid: Pid,
    pub state: State,
    pub cpu: Duration,
    /// The process ended while the shell was not waiting, so `ended` is when
    /// the shell found out and the wall time is only an upper bound.
    pub found_late: bool,
    started: Instant,
    ended: Option<Instant>,
    stopped_at: Option<Instant>,
    paused: Duration,
}

impl Proc {
    pub fn new(pid: Pid, started: Instant) -> Proc {
        Proc {
            pid,
            state: State::Running,
            cpu: Duration::ZERO,
            found_late: false,
            started,
            ended: None,
            stopped_at: None,
            paused: Duration::ZERO,
        }
    }

    fn update(&mut self, state: State, now: Instant) {
        if let Some(at) = self.stopped_at.take() {
            self.paused += now - at;
        }
        match state {
            State::Running => {}
            State::Stopped(_) => self.stopped_at = Some(now),
            State::Exited(_) | State::Killed(_) => self.ended = Some(now),
        }
        self.state = state;
    }

    /// Time from start to end, or to now, without the time spent stopped.
    pub fn wall(&self) -> Duration {
        let end = self.ended.or(self.stopped_at).unwrap_or_else(Instant::now);
        (end - self.started).saturating_sub(self.paused)
    }

    pub fn ended(&self) -> Option<Instant> {
        self.ended
    }
}

pub struct Job {
    pub id: usize,
    pub text: String,
    /// The process group, or `None` when job control is off.
    pub pgid: Option<Pid>,
    pub procs: Vec<Proc>,
    /// Terminal settings to give back when a stopped job continues.
    pub modes: Option<Termios>,
    pub recording: Option<Rc<RefCell<Recording>>>,
    /// The process that carries the data between the stages.
    pub relay: Option<Pid>,
    /// The state changed and the user has not been told.
    pub news: bool,
    /// Orders jobs for `%+` and `%-`.
    recency: u64,
}

impl Job {
    pub fn new(text: String, pgid: Option<Pid>, procs: Vec<Proc>) -> Job {
        Job {
            id: 0,
            text,
            pgid,
            procs,
            modes: None,
            recording: None,
            relay: None,
            news: false,
            recency: 0,
        }
    }

    /// A job runs while any process runs, and is stopped once every process
    /// that is still alive has stopped. Its final state is the last stage's.
    pub fn state(&self) -> State {
        let find = |pred: fn(&State) -> bool| self.procs.iter().map(|p| p.state).find(pred);
        find(|s| *s == State::Running)
            .or_else(|| find(|s| matches!(s, State::Stopped(_))))
            .unwrap_or_else(|| self.procs.last().map_or(State::Exited(0), |p| p.state))
    }

    fn update(&mut self, index: usize, state: State, cpu: Duration, late: bool) {
        let before = self.state();
        let proc = &mut self.procs[index];
        proc.update(state, Instant::now());
        if state.is_done() {
            proc.cpu = cpu;
            proc.found_late = late;
        }
        if let Some(rec) = &self.recording {
            rec.borrow_mut().update(index, proc);
        }
        let after = self.state();
        if let Some(rec) = &self.recording {
            rec.borrow().set_paused(matches!(after, State::Stopped(_)));
        }
        self.news |= after != before;
    }

    /// Marks stopped processes as running, after sending SIGCONT.
    pub fn mark_continued(&mut self) {
        for i in 0..self.procs.len() {
            if matches!(self.procs[i].state, State::Stopped(_)) {
                self.update(i, State::Running, Duration::ZERO, false);
            }
        }
        self.news = false;
    }
}

#[derive(Default)]
pub struct Jobs {
    pub list: Vec<Job>,
    /// Relays that did not end normally.
    failed_relays: Vec<Pid>,
    /// The system has said that there are no children, and none was started
    /// since. Saves a system call for every line of a script.
    childless: bool,
    clock: u64,
}

impl Jobs {
    /// Adds a job under the lowest free number and returns that number.
    pub fn add(&mut self, mut job: Job) -> usize {
        self.childless = false;
        // The relay is alive, so a failure noted under its pid belongs to an
        // older one that nobody asked about.
        self.failed_relays.retain(|pid| Some(*pid) != job.relay);
        // The list is sorted by number, so the first gap is where they differ.
        let gap = self.list.iter().zip(1..).position(|(j, id)| j.id != id);
        let index = gap.unwrap_or(self.list.len());
        let id = index + 1;
        job.id = id;
        self.list.insert(index, job);
        self.touch(id);
        id
    }

    pub fn get(&self, id: usize) -> Option<&Job> {
        self.list.iter().find(|j| j.id == id)
    }

    pub fn get_mut(&mut self, id: usize) -> Option<&mut Job> {
        self.list.iter_mut().find(|j| j.id == id)
    }

    pub fn remove(&mut self, id: usize) -> Option<Job> {
        let i = self.list.iter().position(|j| j.id == id)?;
        Some(self.list.remove(i))
    }

    /// Makes a job the most recent one.
    pub fn touch(&mut self, id: usize) {
        self.clock += 1;
        let now = self.clock;
        if let Some(job) = self.get_mut(id) {
            job.recency = now;
        }
    }

    /// The numbers of the current (`%+`) and previous (`%-`) jobs. Stopped jobs
    /// come first, then the most recent.
    pub fn current(&self) -> (Option<usize>, Option<usize>) {
        let mut order: Vec<&Job> = self.list.iter().collect();
        order.sort_by_key(|j| {
            let stopped = matches!(j.state(), State::Stopped(_));
            std::cmp::Reverse((stopped, j.recency))
        });
        let mut ids = order.iter().map(|j| j.id);
        (ids.next(), ids.next())
    }

    /// Resolves `%1`, `1`, `%+`, `%%`, `%-`, `%name`, or no argument at all.
    pub fn find(&self, spec: Option<&str>) -> Result<usize, String> {
        let (current, previous) = self.current();
        let Some(spec) = spec else {
            return current.ok_or_else(|| "no current job".into());
        };
        let name = spec.strip_prefix('%').unwrap_or(spec);
        let found = match name {
            "" | "%" | "+" => current,
            "-" => previous.or(current),
            _ => match name.parse() {
                Ok(id) => self.get(id).map(|j| j.id),
                Err(_) => {
                    let mut hits = self.list.iter().filter(|j| j.text.starts_with(name));
                    let hit = hits.next().map(|j| j.id);
                    if hits.next().is_some() {
                        return Err(format!("{spec}: ambiguous job"));
                    }
                    hit
                }
            },
        };
        found.ok_or_else(|| format!("{spec}: no such job"))
    }

    /// Collects one state change of any child. With `block`, waits for one.
    /// Returns whether there was one.
    ///
    /// Every wait in the shell goes through here, so a background job that ends
    /// while a foreground job runs is recorded rather than lost.
    pub fn collect(&mut self, block: bool, job_control: bool) -> nix::Result<bool> {
        if self.childless {
            return Err(Errno::ECHILD);
        }
        let mut flags = WaitPidFlag::empty();
        if job_control {
            flags |= WaitPidFlag::WUNTRACED | WaitPidFlag::WCONTINUED;
        }
        if !block {
            flags |= WaitPidFlag::WNOHANG;
        }
        let change = sys::wait_any(flags);
        self.childless = matches!(change, Err(Errno::ECHILD));
        let Some(change) = change? else {
            return Ok(false);
        };
        let state = State::from_wait_status(change.status);
        for job in &mut self.list {
            // A finished process does not count: its pid may have been reused.
            let alive = |p: &Proc| p.pid == change.pid && !p.state.is_done();
            if let Some(i) = job.procs.iter().position(alive) {
                job.update(i, state, change.cpu, !block);
                return Ok(true);
            }
        }
        // Not a stage, so it is a relay.
        if state.is_done() && state != State::Exited(0) {
            self.failed_relays.push(change.pid);
        }
        Ok(true)
    }

    /// Collects a relay that has ended. Returns whether it failed.
    pub fn reap_relay(&mut self, pid: Pid) -> bool {
        while self.collect(false, true) == Ok(true) {}
        let failed = self.failed_relays.iter().position(|p| *p == pid);
        failed.map(|i| self.failed_relays.swap_remove(i)).is_some()
    }

    /// Takes out the finished jobs once the user has been told about them.
    pub fn take_reported(&mut self) -> Vec<Job> {
        self.list.iter_mut().for_each(|j| j.news = false);
        self.list.extract_if(.., |j| j.state().is_done()).collect()
    }

    /// One line of `jobs` output.
    pub fn describe(&self, job: &Job, long: bool) -> String {
        let (current, previous) = self.current();
        let mark = match Some(job.id) {
            id if id == current => '+',
            id if id == previous => '-',
            _ => ' ',
        };
        let state = match job.state() {
            State::Running => "Running".to_string(),
            State::Stopped(_) => "Stopped".to_string(),
            State::Exited(0) => "Done".to_string(),
            State::Exited(code) => format!("Done({code})"),
            State::Killed(sig) => signal_name(sig),
        };
        let pid = if long {
            format!("{} ", job.procs[0].pid)
        } else {
            String::new()
        };
        let amp = if job.state() == State::Running {
            " &"
        } else {
            ""
        };
        format!("[{}]{mark} {pid}{state:<10} {}{amp}\n", job.id, job.text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(text: &str, states: &[State]) -> Job {
        let now = Instant::now();
        let procs = states
            .iter()
            .map(|&s| {
                let mut p = Proc::new(Pid::from_raw(1), now);
                p.state = s;
                p
            })
            .collect();
        Job::new(text.into(), None, procs)
    }

    #[test]
    fn job_state_combines_its_processes() {
        use State::*;
        assert_eq!(job("", &[Exited(0), Running]).state(), Running);
        assert_eq!(job("", &[Stopped(20), Running]).state(), Running);
        assert_eq!(job("", &[Exited(1), Stopped(20)]).state(), Stopped(20));
        assert_eq!(job("", &[Exited(1), Exited(0)]).state(), Exited(0));
        assert_eq!(job("", &[Exited(0), Killed(9)]).state(), Killed(9));
        assert_eq!(Killed(9).code(), 137);
    }

    #[test]
    fn a_reused_relay_pid_does_not_inherit_a_failure() {
        let pid = Pid::from_raw(1);
        let mut jobs = Jobs::default();
        jobs.failed_relays.push(pid);
        let mut next = job("a | b", &[State::Exited(0)]);
        next.relay = Some(pid);
        jobs.add(next);
        assert!(!jobs.reap_relay(pid));
    }

    #[test]
    fn numbers_are_reused_and_stopped_jobs_are_current() {
        let mut jobs = Jobs::default();
        assert_eq!(jobs.add(job("a", &[State::Running])), 1);
        assert_eq!(jobs.add(job("bb", &[State::Stopped(20)])), 2);
        assert_eq!(jobs.add(job("bc", &[State::Running])), 3);
        assert_eq!(jobs.current(), (Some(2), Some(3)));
        assert_eq!(jobs.find(None), Ok(2));
        assert_eq!(jobs.find(Some("%-")), Ok(3));
        assert_eq!(jobs.find(Some("%a")), Ok(1));
        assert!(jobs.find(Some("%b")).unwrap_err().contains("ambiguous"));
        assert!(jobs.find(Some("%9")).is_err());
        jobs.remove(1);
        assert_eq!(jobs.add(job("d", &[State::Running])), 1);
    }
}
