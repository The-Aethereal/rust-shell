//! The relay: a helper process that sits between the stages of a recorded
//! pipeline. For each link it copies bytes from the writing stage to the
//! reading stage, counts them, and keeps the first part of them.
//!
//! ```text
//! stage 1 --pipe--> relay --pipe--> stage 2 --pipe--> relay --pipe--> stage 3
//! ```
//!
//! It is a separate process, not a thread or a loop inside the shell, for two
//! reasons. The shell has to stay single-threaded so that forked children can
//! run builtins safely, and data must keep flowing for background jobs while
//! the shell itself is blocked reading the next command.

use crate::sys;
use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::signal::Signal;
use nix::unistd::{ForkResult, Pid, read, setpgid, write};
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, AsRawFd, OwnedFd, RawFd};
use std::os::unix::fs::FileExt;
use std::rc::Rc;
use std::time::{Duration, Instant};

const BUF_SIZE: usize = 64 * 1024;
/// While nothing moves, the relay wakes up to sample which stages are waiting,
/// backing off to this interval.
const MAX_SLEEP_MS: u16 = 200;
const SAVE_EVERY: Duration = Duration::from_millis(100);

/// The pipe ends for one stage. `None` means the stage inherits the shell's.
#[derive(Default)]
pub struct Ends {
    pub stdin: Option<OwnedFd>,
    pub stdout: Option<OwnedFd>,
}

/// Hands out each stage's pipe ends in order.
pub struct Plumbing {
    /// All ends, made in advance by a relay.
    ready: Option<std::vec::IntoIter<Ends>>,
    /// Without a relay: the read end for the next stage.
    next_stdin: Option<OwnedFd>,
}

impl Plumbing {
    /// Connects stages directly. Each pipe is made just before its writer
    /// starts, so that a long pipeline needs only a few descriptors at a time.
    pub fn direct() -> Plumbing {
        Plumbing {
            ready: None,
            next_stdin: None,
        }
    }

    pub fn next(&mut self, is_last: bool) -> nix::Result<Ends> {
        if let Some(ready) = &mut self.ready {
            return Ok(ready.next().unwrap_or_default());
        }
        let stdin = self.next_stdin.take();
        let stdout = if is_last {
            None
        } else {
            let (r, w) = sys::pipe()?;
            self.next_stdin = Some(r);
            Some(w)
        };
        Ok(Ends { stdin, stdout })
    }
}

/// Counters for the bytes between two neighbouring stages.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LinkStats {
    /// Bytes the writing stage produced.
    pub produced: u64,
    /// Bytes passed on to the reading stage's pipe.
    pub delivered: u64,
    /// Bytes stored in the capture. Always a prefix of what was produced.
    pub kept: u64,
    /// The writing stage closed its output, so `produced` is everything.
    pub eof: bool,
    /// The reading stage closed its input first, as `head` does.
    pub reader_gone: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Stats {
    /// When these numbers were saved, measured from the launch.
    pub elapsed: Duration,
    pub links: Vec<LinkStats>,
    /// Per stage: time it had input available and room for output, so that
    /// nothing but the stage itself was holding the pipeline up. The relay
    /// cannot see processes exit, so it goes on counting a stage that has
    /// closed its pipes. The shell, which can, corrects this in `flight`.
    pub busy: Vec<Duration>,
}

const WORDS_PER_LINK: usize = 5;

/// The stats file starts with one byte written by the shell: whether the job
/// is stopped. The relay's numbers follow. Reading them while the relay is
/// writing can mix old and new values, so `flight` only calls a capture
/// complete once the relay has ended.
const STATS_AT: u64 = 8;

impl Stats {
    /// A fixed layout of little-endian words, so that the relay can overwrite
    /// it in place with one `pwrite`.
    fn encode(&self) -> Vec<u8> {
        #[allow(clippy::cast_possible_truncation)] // 2^64 ns is 584 years
        let nanos = |d: &Duration| d.as_nanos() as u64;
        let mut words = vec![nanos(&self.elapsed)];
        for l in &self.links {
            words.extend([
                l.produced,
                l.delivered,
                l.kept,
                l.eof.into(),
                l.reader_gone.into(),
            ]);
        }
        words.extend(self.busy.iter().map(nanos));
        words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    fn decode(bytes: &[u8], links: usize) -> Stats {
        let words: Vec<u64> = bytes
            .as_chunks()
            .0
            .iter()
            .map(|c| u64::from_le_bytes(*c))
            .collect();
        let split = 1 + links * WORDS_PER_LINK;
        Stats {
            elapsed: Duration::from_nanos(words[0]),
            links: words[1..split]
                .as_chunks::<WORDS_PER_LINK>()
                .0
                .iter()
                .map(|w| LinkStats {
                    produced: w[0],
                    delivered: w[1],
                    kept: w[2],
                    eof: w[3] != 0,
                    reader_gone: w[4] != 0,
                })
                .collect(),
            busy: words[split..]
                .iter()
                .map(|&n| Duration::from_nanos(n))
                .collect(),
        }
    }
}

/// The shell's handle on a relay process.
pub struct Relay {
    pub pid: Pid,
    stats: File,
    pub captures: Vec<Rc<File>>,
    /// The relay holds the other end, so this reaches end-of-file on its exit.
    done: OwnedFd,
}

impl Relay {
    /// Creates the pipes for `n` stages and forks the relay that joins them.
    /// `limits[i]` is how many bytes to keep between stage `i` and `i + 1`.
    pub fn start(limits: &[u64], epoch: Instant) -> io::Result<(Plumbing, Relay)> {
        let n = limits.len() + 1;
        let mut ends: Vec<Ends> = (0..n).map(|_| Ends::default()).collect();
        let mut links = Vec::new();
        let mut captures = Vec::new();
        for (i, &limit) in limits.iter().enumerate() {
            let (up, stage_out) = sys::pipe()?;
            let (stage_in, down) = sys::pipe()?;
            // Each end of a pipe has its own status flags, so the stages'
            // ends stay blocking.
            sys::set_nonblocking(&up)?;
            sys::set_nonblocking(&down)?;
            ends[i].stdout = Some(stage_out);
            ends[i + 1].stdin = Some(stage_in);
            let file = Rc::new(sys::anonymous_file()?);
            captures.push(file.clone());
            links.push(Link::new(up, down, file, limit));
        }
        let stats = sys::anonymous_file()?;
        let empty = Stats {
            links: vec![LinkStats::default(); links.len()],
            busy: vec![Duration::ZERO; n],
            ..Stats::default()
        };
        stats.write_all_at(&[0], 0)?;
        stats.write_all_at(&empty.encode(), STATS_AT)?;
        let (done, done_writer) = sys::pipe()?;
        let done = sys::internal_dup(done)?;

        match sys::fork()? {
            ForkResult::Child => {
                // The stages' ends must close here, or no stage would ever
                // see end-of-file or SIGPIPE.
                drop(ends);
                drop(done);
                let mut keep = vec![stats.as_raw_fd(), done_writer.as_raw_fd()];
                for link in &links {
                    let ends = [&link.up, &link.down].into_iter().flatten();
                    keep.extend(ends.map(AsRawFd::as_raw_fd));
                    keep.push(link.file.as_raw_fd());
                }
                detach(&keep);
                run(links, &stats, empty, epoch);
                sys::exit_now(0) // closes `done_writer` last
            }
            ForkResult::Parent { child } => {
                let relay = Relay {
                    pid: child,
                    stats,
                    captures,
                    done,
                };
                let plumbing = Plumbing {
                    ready: Some(ends.into_iter()),
                    next_stdin: None,
                };
                Ok((plumbing, relay))
            }
        }
    }

    /// Waits briefly for the relay to finish. It normally ends just after the
    /// last stage, but it stays while a leftover process holds a pipe open.
    pub fn settle(&self, timeout_ms: u16) -> bool {
        let mut fds = [PollFd::new(self.done.as_fd(), PollFlags::POLLIN)];
        poll(&mut fds, PollTimeout::from(timeout_ms)).is_ok_and(|n| n > 0)
    }

    pub fn set_paused(&self, paused: bool) {
        let _ = self.stats.write_all_at(&[paused.into()], 0);
    }

    pub fn stats(&self) -> io::Result<Stats> {
        let links = self.captures.len();
        let mut buf = vec![0; 8 * (1 + links * WORDS_PER_LINK + links + 1)];
        self.stats.read_exact_at(&mut buf, STATS_AT)?;
        Ok(Stats::decode(&buf, links))
    }
}

/// Cuts the relay off from everything but its pipes.
///
/// In its own process group it is not stopped by Ctrl-Z or killed by Ctrl-C: it
/// ends when the stages do, and so always delivers what they had already
/// written. It also lets go of every other descriptor. Holding a copy of, say,
/// the shell's standard output would keep an outer pipeline waiting for
/// end-of-file, and an old recording would stay in memory.
fn detach(keep: &[RawFd]) {
    let _ = setpgid(Pid::from_raw(0), Pid::from_raw(0));
    sys::ignore(Signal::SIGPIPE); // see EPIPE instead
    // Under `ulimit -f` or `ulimit -t`, these would kill the relay and cut the
    // data short. A capture that may not grow gives EFBIG instead, and is then
    // reported as truncated.
    sys::ignore(Signal::SIGXFSZ);
    sys::ignore(Signal::SIGXCPU);
    if let Ok(null) = File::options().read(true).write(true).open("/dev/null") {
        for fd in 0..=2 {
            let _ = sys::dup_onto(&null, fd);
        }
    }
    let open = std::fs::read_dir("/dev/fd").into_iter().flatten().flatten();
    let open: Vec<RawFd> = open
        .filter_map(|e| e.file_name().to_str()?.parse().ok())
        .collect();
    for fd in open {
        if fd > 2 && !keep.contains(&fd) {
            sys::close_fd(fd);
        }
    }
}

struct Link {
    up: Option<OwnedFd>,
    down: Option<OwnedFd>,
    buf: Vec<u8>,
    /// The part of `buf` still to be delivered.
    pending: std::ops::Range<usize>,
    file: Rc<File>,
    limit: u64,
    stats: LinkStats,
}

impl Link {
    fn new(up: OwnedFd, down: OwnedFd, file: Rc<File>, limit: u64) -> Link {
        Link {
            up: Some(up),
            down: Some(down),
            buf: vec![0; BUF_SIZE],
            pending: 0..0,
            file,
            limit,
            stats: LinkStats::default(),
        }
    }

    fn is_open(&self) -> bool {
        self.down.is_some()
    }

    /// The reading stage is waiting for data that has not been written yet.
    fn is_starved(&self) -> bool {
        match &self.down {
            Some(down) => self.pending.is_empty() && sys::bytes_in_pipe(down) == 0,
            None => false,
        }
    }

    /// The writing stage has output that nobody is taking. Once it has closed
    /// its output it can no longer be held up, even if data is still queued.
    fn blocks_writer(&self) -> bool {
        !self.pending.is_empty() && self.up.as_ref().is_some_and(|up| !writer_is_gone(up))
    }

    /// Moves what can be moved without blocking. Returns whether anything was.
    fn pump(&mut self) -> bool {
        let before = (self.stats, self.is_open());
        self.deliver();
        if self.pending.is_empty() && self.fill() {
            self.deliver();
        }
        if self.up.is_none() && self.pending.is_empty() {
            self.down = None; // pass end-of-file on
        }
        before != (self.stats, self.is_open())
    }

    /// Reads one buffer from the writing stage. Returns whether data arrived.
    fn fill(&mut self) -> bool {
        let Some(up) = &self.up else { return false };
        match read(up, &mut self.buf) {
            Ok(0) => {
                self.stats.eof = true;
                self.up = None;
                false
            }
            Ok(n) => {
                self.stats.produced += n as u64;
                self.keep(n);
                self.pending = 0..n;
                true
            }
            Err(_) => false, // EAGAIN or EINTR
        }
    }

    /// Stores the first `n` bytes of the buffer, up to the limit. A prefix is
    /// kept, rather than a sample or the tail, because only a prefix can be
    /// fed to a new stage and mean the same as the original data.
    fn keep(&mut self, n: usize) {
        let room = self.limit - self.stats.kept;
        let take = usize::try_from(room).unwrap_or(usize::MAX).min(n);
        match self.file.write_all_at(&self.buf[..take], self.stats.kept) {
            Ok(()) => self.stats.kept += take as u64,
            // No room, or over the file size limit. The pipeline matters more
            // than the recording, so stop keeping data and carry on.
            Err(_) => self.limit = self.stats.kept,
        }
    }

    fn deliver(&mut self) {
        while !self.pending.is_empty() {
            let Some(down) = &self.down else { return };
            match write(down, &self.buf[self.pending.clone()]) {
                Ok(n) => {
                    self.stats.delivered += n as u64;
                    self.pending.start += n;
                }
                Err(Errno::EINTR) => {}
                Err(Errno::EAGAIN) => return,
                Err(_) => return self.reader_left(),
            }
        }
    }

    /// The reading stage exited or closed its input. Closing the upstream pipe
    /// makes the writing stage's next write fail with SIGPIPE, as it would
    /// without a relay. It may happen later, though: the relay's buffer and the
    /// second pipe let the writer get up to about 128 KiB further ahead.
    fn reader_left(&mut self) {
        // The writer may have finished already, with its last bytes and the
        // end-of-file still in the pipe. Then nothing was cut short. Reading
        // only what is there now keeps this from following an endless writer.
        let mut waiting = self.up.as_ref().map_or(0, sys::bytes_in_pipe);
        while waiting > 0 && self.fill() {
            waiting = waiting.saturating_sub(self.pending.len());
        }
        self.fill();
        self.pending = 0..0;
        self.stats.reader_gone = !self.stats.eof;
        self.up = None;
        self.down = None;
    }
}

fn run(mut links: Vec<Link>, file: &File, mut stats: Stats, epoch: Instant) {
    let mut sleep_ms = 1;
    let mut last = Instant::now();
    let mut saved = last;
    // Which stages are holding the pipeline up right now.
    let mut busy = vec![true; links.len() + 1];

    while links.iter().any(Link::is_open) {
        let gone = wait(&links, sleep_ms);
        let now = Instant::now();
        // A longer gap means that the relay itself was suspended.
        let limit = Duration::from_millis(u64::from(sleep_ms) + 100);
        let dt = (now - last).min(limit);
        last = now;
        let mut progress = false;
        for (link, gone) in links.iter_mut().zip(gone) {
            if gone {
                link.reader_left();
                progress = true;
            } else {
                progress |= link.pump();
            }
        }
        // While the job is stopped nothing moves, and no stage is to blame.
        if progress || !is_paused(file) {
            let blamed = stats.busy.iter_mut().zip(&busy).filter(|(_, b)| **b);
            blamed.for_each(|(total, _)| *total += dt);
        }
        for (i, busy) in busy.iter_mut().enumerate() {
            let has_input = i == 0 || !links[i - 1].is_starved();
            let has_room = links.get(i).is_none_or(|out| !out.blocks_writer());
            *busy = has_input && has_room;
        }
        sleep_ms = if progress {
            1
        } else {
            (sleep_ms * 2).min(MAX_SLEEP_MS)
        };

        if now - saved >= SAVE_EVERY || !links.iter().any(Link::is_open) {
            saved = now;
            stats.elapsed = epoch.elapsed();
            stats.links = links.iter().map(|l| l.stats).collect();
            let _ = file.write_all_at(&stats.encode(), STATS_AT);
        }
    }
}

fn is_paused(file: &File) -> bool {
    let mut byte = [0];
    file.read_exact_at(&mut byte, 0).is_ok() && byte[0] != 0
}

/// Sleeps until some link can move data or the timeout passes. Returns, for
/// each link, whether its reading stage has gone.
fn wait(links: &[Link], timeout_ms: u16) -> Vec<bool> {
    let mut fds = Vec::new();
    for link in links {
        // Asking about hang-ups on the way down releases an idle writer as soon
        // as its reader exits.
        if let Some(down) = &link.down {
            let blocked = !link.pending.is_empty();
            let want = if blocked {
                PollFlags::POLLOUT
            } else {
                PollFlags::POLLHUP
            };
            fds.push(PollFd::new(down.as_fd(), want));
            if let Some(up) = link.up.as_ref().filter(|_| !blocked) {
                fds.push(PollFd::new(up.as_fd(), PollFlags::POLLIN));
            }
        }
    }
    let _ = poll(&mut fds, PollTimeout::from(timeout_ms)); // EINTR is a wake-up too
    links
        .iter()
        .map(|l| l.down.as_ref().is_some_and(reader_is_gone))
        .collect()
}

/// A separate check that does not sleep, because asking for POLLOUT above would
/// return at once whenever the pipe has room, and macOS reports a closed reader
/// reliably only to a poll that asks for it.
fn reader_is_gone(down: &OwnedFd) -> bool {
    other_end_closed(down, PollFlags::POLLOUT)
}

/// POLLHUP is reported even while unread data remains in the pipe.
fn writer_is_gone(up: &OwnedFd) -> bool {
    other_end_closed(up, PollFlags::POLLIN)
}

fn other_end_closed(fd: &OwnedFd, events: PollFlags) -> bool {
    let mut fds = [PollFd::new(fd.as_fd(), events)];
    let gone = PollFlags::POLLERR | PollFlags::POLLHUP;
    poll(&mut fds, PollTimeout::ZERO).is_ok()
        && fds[0].revents().is_some_and(|r| r.intersects(gone))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stats_survive_encoding() {
        let link = LinkStats {
            produced: 10,
            delivered: 7,
            kept: 5,
            eof: true,
            reader_gone: false,
        };
        let stats = Stats {
            elapsed: Duration::from_millis(3),
            links: vec![link, LinkStats::default()],
            busy: vec![Duration::from_nanos(1); 3],
        };
        let back = Stats::decode(&stats.encode(), 2);
        assert_eq!(back.links, stats.links);
        assert_eq!(back.busy, stats.busy);
        assert_eq!(back.elapsed, stats.elapsed);
    }

    /// Builds a link whose outer ends the test holds.
    fn link(limit: u64) -> (OwnedFd, Link, OwnedFd) {
        let (up, writer) = sys::pipe().unwrap();
        let (reader, down) = sys::pipe().unwrap();
        sys::set_nonblocking(&up).unwrap();
        sys::set_nonblocking(&down).unwrap();
        let file = Rc::new(sys::anonymous_file().unwrap());
        (writer, Link::new(up, down, file, limit), reader)
    }

    #[test]
    fn a_link_keeps_a_prefix_and_delivers_everything() {
        let (writer, mut link, reader) = link(4);
        write(&writer, b"abcdefgh").unwrap();
        assert!(link.pump());
        drop(writer);
        link.pump();
        assert!(!link.is_open());
        let mut buf = [0; 16];
        assert_eq!(read(&reader, &mut buf), Ok(8));
        assert_eq!(read(&reader, &mut buf), Ok(0));
        assert_eq!(
            link.stats,
            LinkStats {
                produced: 8,
                delivered: 8,
                kept: 4,
                eof: true,
                reader_gone: false
            }
        );
        let mut kept = [0; 4];
        link.file.read_exact_at(&mut kept, 0).unwrap();
        assert_eq!(&kept, b"abcd");
    }

    #[test]
    fn a_full_reader_blocks_the_link_without_losing_data() {
        let (writer, mut link, reader) = link(u64::MAX);
        sys::set_nonblocking(&writer).unwrap();
        sys::set_nonblocking(&reader).unwrap();
        let chunk = [b'x'; 4096];
        let (mut sent, mut got) = (0, 0);
        // Fill both pipes and the buffer until nothing moves.
        loop {
            let n = write(&writer, &chunk).unwrap_or(0);
            sent += n;
            if !link.pump() && n == 0 {
                break;
            }
        }
        assert!(!link.pending.is_empty());
        drop(writer);
        let mut buf = [0; 4096];
        loop {
            match read(&reader, &mut buf) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(_) => assert!(link.pump()),
            }
        }
        assert_eq!(sent, got);
    }

    #[test]
    fn a_departed_reader_is_noticed_while_idle() {
        let (writer, mut link, reader) = link(100);
        assert_eq!(wait(std::slice::from_ref(&link), 0), [false]);
        drop(reader);
        let start = Instant::now();
        assert_eq!(wait(std::slice::from_ref(&link), 5000), [true]);
        assert!(start.elapsed() < Duration::from_secs(2), "not woken up");
        link.reader_left();
        assert!(link.stats.reader_gone);
        assert_eq!(write(&writer, b"x"), Err(Errno::EPIPE));
    }

    #[test]
    fn a_reader_leaving_after_the_writer_finished_is_not_a_cut() {
        let (writer, mut link, reader) = link(100);
        write(&writer, b"x").unwrap();
        link.pump();
        drop((writer, reader));
        link.reader_left();
        assert!(link.stats.eof && !link.stats.reader_gone);
    }
}
