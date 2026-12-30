//! All `unsafe` code in the shell lives here, behind safe functions. Each
//! block says why it is sound.
//!
//! One fact is used repeatedly: the shell never starts a thread. POSIX only
//! allows async-signal-safe calls between `fork` and `exec` in a
//! multi-threaded process, because another thread might hold a lock (such as
//! the allocator's) at the moment of the fork. With one thread no lock can be
//! held, so a forked child may run ordinary Rust, which is how builtins and
//! background lists work inside pipelines.

use nix::errno::Errno;
use nix::fcntl::{FcntlArg, FdFlag, OFlag, fcntl};
use nix::sys::signal::{
    SaFlags, SigAction, SigHandler, SigSet, SigmaskHow, Signal, sigaction, sigprocmask,
};
use nix::sys::wait::WaitPidFlag;
use nix::unistd::{ForkResult, Pid};
use std::fs::File;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Descriptors the shell keeps for itself are numbered from here up. Scripts
/// can only name single digits, so they cannot touch or collide with them.
const INTERNAL_FD_MIN: RawFd = 10;

pub fn fork() -> nix::Result<ForkResult> {
    // SAFETY: the process is single-threaded (see the module comment).
    unsafe { nix::unistd::fork() }
}

/// Ends a forked child at once. `std::process::exit` would run exit handlers
/// that belong to the parent, such as saving the history.
pub fn exit_now(status: i32) -> ! {
    // SAFETY: `_exit` takes any integer, has no preconditions and never returns.
    unsafe { libc::_exit(status) }
}

/// Borrows a descriptor that a command may name: open, and not one of the
/// shell's own, which are all close-on-exec.
pub fn user_fd(fd: RawFd) -> Option<BorrowedFd<'static>> {
    // SAFETY: if the number is not open, `fcntl` fails with EBADF and the borrow
    // is dropped. Inherited descriptors are only closed in a child that is
    // setting up its redirections, and no borrow is alive at that point.
    let fd = unsafe { BorrowedFd::borrow_raw(fd) };
    let flags = fcntl(fd, FcntlArg::F_GETFD).ok()?;
    let internal = FdFlag::from_bits_truncate(flags).contains(FdFlag::FD_CLOEXEC);
    (!internal).then_some(fd)
}

/// Makes `target` refer to the same file as `fd`, and inheritable.
pub fn dup_onto(fd: impl AsFd, target: RawFd) -> nix::Result<()> {
    let fd = fd.as_fd();
    if fd.as_raw_fd() == target {
        // dup2 would do nothing here and leave close-on-exec set.
        return fcntl(fd, FcntlArg::F_SETFD(FdFlag::empty())).map(drop);
    }
    // SAFETY: `fd` is open. `target` is 0-9, and this is only called in forked
    // children. There, every `OwnedFd` still in use is numbered 10 or above
    // (see `internal_dup`) or is one of the stage's pipe ends, which are dropped
    // before any redirection is applied. So no owned descriptor is replaced.
    Errno::result(unsafe { libc::dup2(fd.as_raw_fd(), target) }).map(drop)
}

pub fn close_fd(target: RawFd) {
    // SAFETY: as for `dup_onto`; closing a number that is not open is harmless.
    unsafe { libc::close(target) };
}

/// Duplicates a descriptor to a number outside the user's range, close-on-exec.
pub fn internal_dup(fd: impl AsFd) -> nix::Result<OwnedFd> {
    let new = fcntl(fd, FcntlArg::F_DUPFD_CLOEXEC(INTERNAL_FD_MIN))?;
    // SAFETY: `fcntl` just returned this new descriptor, so nothing else owns it.
    Ok(unsafe { OwnedFd::from_raw_fd(new) })
}

/// A pipe with both ends close-on-exec, returned as (read, write). macOS has no
/// `pipe2`; setting the flag afterwards is safe because no other thread can
/// fork in between.
pub fn pipe() -> nix::Result<(OwnedFd, OwnedFd)> {
    let (r, w) = nix::unistd::pipe()?;
    for fd in [&r, &w] {
        fcntl(fd, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
    }
    Ok((r, w))
}

pub fn set_nonblocking(fd: impl AsFd) -> nix::Result<()> {
    fcntl(fd, FcntlArg::F_SETFL(OFlag::O_NONBLOCK)).map(drop)
}

/// Undoes `O_NONBLOCK`. The flag belongs to the open terminal and not to one
/// process, so a command that sets it and exits leaves it set for the shell.
pub fn set_blocking(fd: impl AsFd) {
    if let Ok(flags) = fcntl(&fd, FcntlArg::F_GETFL) {
        let flags = OFlag::from_bits_truncate(flags);
        if flags.contains(OFlag::O_NONBLOCK) {
            let _ = fcntl(&fd, FcntlArg::F_SETFL(flags - OFlag::O_NONBLOCK));
        }
    }
}

/// Bytes waiting in a pipe, asked through either end. Returns 0 if the
/// platform cannot say.
pub fn bytes_in_pipe(fd: impl AsFd) -> usize {
    let mut n: libc::c_int = 0;
    // SAFETY: FIONREAD writes one int through the pointer, which is valid.
    let rc = unsafe { libc::ioctl(fd.as_fd().as_raw_fd(), libc::FIONREAD, &raw mut n) };
    if rc == 0 {
        usize::try_from(n).unwrap_or(0)
    } else {
        0
    }
}

/// An anonymous file: it has no name, so other users cannot open it, and it
/// disappears when the last descriptor closes, even after a crash.
pub fn anonymous_file() -> std::io::Result<File> {
    let fd = anonymous_fd()?;
    Ok(File::from(internal_dup(fd)?))
}

#[cfg(target_os = "linux")]
fn anonymous_fd() -> std::io::Result<OwnedFd> {
    use nix::sys::memfd::{MFdFlags, memfd_create};
    Ok(memfd_create(c"pitot", MFdFlags::MFD_CLOEXEC)?)
}

/// Without memfd, use a file that is unlinked as soon as it is created.
#[cfg(not(target_os = "linux"))]
fn anonymous_fd() -> std::io::Result<OwnedFd> {
    use std::os::unix::fs::OpenOptionsExt;
    let (dir, pid) = (std::env::temp_dir(), std::process::id());
    let mut attempt = 0;
    loop {
        let path = dir.join(format!("pitot-{pid}-{attempt}"));
        let file = File::options()
            .read(true)
            .write(true)
            .create_new(true) // never follows a symlink planted at this name
            .mode(0o600)
            .open(&path);
        match file {
            Ok(file) => {
                std::fs::remove_file(&path)?;
                return Ok(file.into());
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && attempt < 1000 => {
                attempt += 1;
            }
            Err(e) => return Err(e),
        }
    }
}

/// A change of state in a child process.
pub struct Change {
    pub pid: Pid,
    /// The raw status, for `WIFEXITED` and friends. nix's decoded form rejects
    /// real-time signals, which would make the shell lose track of the child.
    pub status: i32,
    pub cpu: Duration,
}

/// Waits for any child to change state, or returns `None` if WNOHANG was given
/// and nothing changed. Unlike `waitpid`, `wait4` also gives the CPU time that
/// child used.
pub fn wait_any(flags: WaitPidFlag) -> nix::Result<Option<Change>> {
    let mut status: libc::c_int = 0;
    // SAFETY: `rusage` is a plain C struct of integers, for which all-zero bytes
    // are a valid value.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers refer to live, writable values of the right type.
    let pid = unsafe { libc::wait4(-1, &raw mut status, flags.bits(), &raw mut usage) };
    let pid = Errno::result(pid)?;
    if pid == 0 {
        return Ok(None);
    }
    let time = |t: libc::timeval| {
        let secs = u64::try_from(t.tv_sec).unwrap_or(0);
        let micros = u64::try_from(t.tv_usec).unwrap_or(0);
        Duration::from_secs(secs) + Duration::from_micros(micros)
    };
    Ok(Some(Change {
        pid: Pid::from_raw(pid),
        status,
        cpu: time(usage.ru_utime) + time(usage.ru_stime),
    }))
}

/// Describes an error the way other programs do.
pub fn reason(e: Errno) -> String {
    let text = std::io::Error::from(e).to_string();
    match text.split_once(" (os error") {
        Some((text, _)) => text.to_string(),
        None => text,
    }
}

static INTERRUPTED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_sigint(_: libc::c_int) {
    // Storing to a lock-free atomic is async-signal-safe.
    INTERRUPTED.store(true, Ordering::Relaxed);
}

extern "C" fn on_sigchld(_: libc::c_int) {}

/// Whether Ctrl-C was pressed since the current command line started.
pub fn interrupted() -> bool {
    INTERRUPTED.load(Ordering::Relaxed)
}

pub fn set_interrupted(value: bool) {
    INTERRUPTED.store(value, Ordering::Relaxed);
}

/// Signals that an interactive shell must survive, and that its children must
/// receive normally.
const SHELL_SIGNALS: [Signal; 6] = [
    Signal::SIGINT,
    Signal::SIGQUIT,
    Signal::SIGTERM,
    Signal::SIGTSTP,
    Signal::SIGTTIN,
    Signal::SIGTTOU,
];

/// Returns the handler that was there before.
fn set_handler(signal: Signal, handler: SigHandler) -> Option<SigHandler> {
    // No SA_RESTART: a blocked system call must return EINTR on Ctrl-C.
    let action = SigAction::new(handler, SaFlags::empty(), SigSet::empty());
    // SAFETY: the only handlers ever installed are the two above, which are
    // async-signal-safe. Failure is impossible for these signal numbers.
    let old = unsafe { sigaction(signal, &action) };
    old.ok().map(|old| old.handler())
}

pub fn ignore(signal: Signal) {
    set_handler(signal, SigHandler::SigIgn);
}

pub fn set_default(signal: Signal) {
    set_handler(signal, SigHandler::SigDfl);
}

pub fn install_shell_signals() {
    SHELL_SIGNALS.into_iter().for_each(ignore);
    set_handler(Signal::SIGINT, SigHandler::Handler(on_sigint));
}

static FILE_SIZE_IGNORED: AtomicBool = AtomicBool::new(false);

/// Ignores SIGXFSZ in the shell, and remembers whether it was ignored before.
pub fn ignore_file_size_signal() {
    let old = set_handler(Signal::SIGXFSZ, SigHandler::SigIgn);
    let ignored = matches!(old, Some(SigHandler::SigIgn));
    FILE_SIZE_IGNORED.store(ignored, Ordering::Relaxed);
}

/// Gives a child the default signal behaviour. Ignored signals survive `exec`,
/// so this must happen before it. The shell itself always ignores SIGPIPE (the
/// Rust runtime does that at startup) and SIGXFSZ. Only for the second it is
/// known whether whoever started the shell had it ignored.
pub fn reset_signals(interactive: bool) {
    set_default(Signal::SIGPIPE);
    if !FILE_SIZE_IGNORED.load(Ordering::Relaxed) {
        set_default(Signal::SIGXFSZ);
    }
    if interactive {
        SHELL_SIGNALS.into_iter().for_each(set_default);
    }
}

/// Blocks a set of signals until dropped. A blocked signal is not lost: it is
/// delivered when the old mask returns.
pub struct Blocked(SigSet);

impl Blocked {
    fn new(signals: &SigSet) -> Blocked {
        let mut old = SigSet::empty();
        let _ = sigprocmask(SigmaskHow::SIG_BLOCK, Some(signals), Some(&mut old));
        Blocked(old)
    }

    /// Held across `fork`. A new child owns the terminal for a moment before it
    /// has replaced the shell's signal handlers, and a Ctrl-C in that moment
    /// would otherwise be swallowed by the shell's handler.
    pub fn around_fork() -> Blocked {
        Blocked::new(&SHELL_SIGNALS.into_iter().collect())
    }
}

impl Drop for Blocked {
    fn drop(&mut self) {
        let _ = sigprocmask(SigmaskHow::SIG_SETMASK, Some(&self.0), None);
    }
}

/// Lets the `wait` builtin sleep until a child changes state or Ctrl-C is
/// pressed. Calling `wait4` directly would have a race: a SIGINT that arrives
/// just before the call sets the flag, and then the call blocks anyway. Here
/// both signals stay blocked except inside `sigsuspend`, which unblocks them
/// and sleeps in one atomic step.
pub struct ChildWatch(Blocked);

impl ChildWatch {
    pub fn new() -> ChildWatch {
        // An ignored or default SIGCHLD would not end `sigsuspend`.
        set_handler(Signal::SIGCHLD, SigHandler::Handler(on_sigchld));
        let signals = [Signal::SIGCHLD, Signal::SIGINT].into_iter().collect();
        ChildWatch(Blocked::new(&signals))
    }

    pub fn sleep(&self) {
        let _ = self.0.0.suspend(); // always returns EINTR
    }
}

impl Drop for ChildWatch {
    fn drop(&mut self) {
        set_default(Signal::SIGCHLD);
    }
}
