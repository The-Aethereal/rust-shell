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
use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, sigaction};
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
    // is dropped. The shell never closes an inherited descriptor, so one that
    // is open stays open.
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
    // SAFETY: `fd` is open. `target` is a descriptor number chosen by the user
    // (0-9) and never one owned by an `OwnedFd` still in use, because the shell
    // calls this only in a child that is about to run its command.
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

static INTERRUPTED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_sigint(_: libc::c_int) {
    // Storing to a lock-free atomic is async-signal-safe.
    INTERRUPTED.store(true, Ordering::Relaxed);
}

/// Whether Ctrl-C was pressed since the last call.
pub fn take_interrupt() -> bool {
    INTERRUPTED.swap(false, Ordering::Relaxed)
}

/// Signals an interactive shell must survive but its children must not ignore.
const JOB_SIGNALS: [Signal; 5] = [
    Signal::SIGINT,
    Signal::SIGQUIT,
    Signal::SIGTSTP,
    Signal::SIGTTIN,
    Signal::SIGTTOU,
];

fn set_handler(signal: Signal, handler: SigHandler) {
    // No SA_RESTART: a blocked system call must return EINTR on Ctrl-C.
    let action = SigAction::new(handler, SaFlags::empty(), SigSet::empty());
    // SAFETY: the only handler ever installed is `on_sigint`, which is
    // async-signal-safe. Failure is impossible for these signal numbers.
    let _ = unsafe { sigaction(signal, &action) };
}

pub fn ignore(signal: Signal) {
    set_handler(signal, SigHandler::SigIgn);
}

pub fn install_shell_signals() {
    JOB_SIGNALS.into_iter().for_each(ignore);
    set_handler(Signal::SIGINT, SigHandler::Handler(on_sigint));
}

/// Gives a child the default signal behaviour. Ignored signals survive `exec`,
/// so this must happen before it. SIGPIPE is included because the Rust runtime
/// ignores it at startup.
pub fn reset_signals(job_control: bool) {
    set_handler(Signal::SIGPIPE, SigHandler::SigDfl);
    if job_control {
        for signal in JOB_SIGNALS {
            set_handler(signal, SigHandler::SigDfl);
        }
    }
}
