//! Redirections: opening them, and applying them to a process.

use crate::ast::{Bytes, Redir, RedirKind};
use crate::env::Env;
use crate::{expand, sys};
use nix::errno::Errno;
use nix::fcntl::{OFlag, open};
use nix::sys::stat::Mode;
use nix::unistd::write;
use std::ffi::OsStr;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;

/// The descriptors a command sees where they differ from the shell's own.
///
/// An external command's child applies them with `dup2`. A builtin running in
/// the shell looks its output up here instead, so the shell's own descriptors
/// are never changed and never need restoring.
#[derive(Default)]
pub struct Fds(Vec<(RawFd, Option<OwnedFd>)>);

impl Fds {
    /// Opens redirections from left to right, so that `>f 2>&1` and `2>&1 >f`
    /// differ as they should.
    ///
    /// An error is reported where the redirections so far say it should go, so
    /// `cat 2>/dev/null <missing` is silent.
    pub fn open(env: &Env, redirs: &[Redir]) -> Option<Fds> {
        let mut fds = Fds::default();
        for r in redirs {
            if let Err(msg) = fds.add(env, r) {
                fds.error(&msg);
                return None;
            }
        }
        Some(fds)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn add(&mut self, env: &Env, r: &Redir) -> Result<(), String> {
        let target = expand::single(env, &r.target);
        let shown = String::from_utf8_lossy(&target).into_owned();
        let source = match r.kind {
            RedirKind::Read => Some(open_file(&target, OFlag::O_RDONLY)),
            RedirKind::Write => Some(open_file(
                &target,
                OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_TRUNC,
            )),
            RedirKind::Append => Some(open_file(
                &target,
                OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_APPEND,
            )),
            RedirKind::Dup if target == b"-" => None,
            RedirKind::Dup => {
                let fd = match target.as_slice() {
                    [d @ b'0'..=b'9'] => RawFd::from(d - b'0'),
                    _ => return Err(format!("{shown}: not a file descriptor")),
                };
                Some(self.get(fd).ok_or(Errno::EBADF).and_then(sys::internal_dup))
            }
        };
        let source = source
            .transpose()
            .map_err(|e| format!("{shown}: {}", sys::reason(e)))?;
        self.0.retain(|(fd, _)| *fd != r.fd);
        self.0.push((r.fd, source));
        Ok(())
    }

    /// The file behind a descriptor number, as the command sees it.
    fn get(&self, fd: RawFd) -> Option<BorrowedFd<'_>> {
        match self.0.iter().find(|(n, _)| *n == fd) {
            Some((_, source)) => source.as_ref().map(AsFd::as_fd),
            None => sys::user_fd(fd),
        }
    }

    /// Installs the redirections in a child process.
    pub fn apply(self) -> nix::Result<()> {
        for (target, source) in &self.0 {
            match source {
                Some(fd) => sys::dup_onto(fd, *target)?,
                None => sys::close_fd(*target),
            }
        }
        Ok(())
    }

    /// Writes to the command's standard output or error.
    pub fn write(&self, fd: RawFd, mut data: &[u8]) -> nix::Result<()> {
        let fd = self.get(fd).ok_or(Errno::EBADF)?;
        while !data.is_empty() {
            match write(fd, data) {
                Ok(n) => data = &data[n..],
                Err(Errno::EINTR) if !sys::interrupted() => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    pub fn error(&self, msg: &str) {
        let _ = self.write(2, format!("pitot: {msg}\n").as_bytes());
    }
}

/// Opened through nix rather than std, which retries on EINTR: opening a FIFO
/// blocks, and Ctrl-C has to be able to end that.
fn open_file(path: &Bytes, flags: OFlag) -> nix::Result<OwnedFd> {
    let mode = Mode::from_bits_truncate(0o666);
    let fd = open(OsStr::from_bytes(path), flags | OFlag::O_CLOEXEC, mode)?;
    sys::internal_dup(fd)
}
