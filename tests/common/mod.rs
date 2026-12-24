//! Helpers shared by the integration tests.
#![allow(dead_code)] // each test binary uses a different part

use nix::pty::{Winsize, openpty};
use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

/// The shell under test. `PITOT_TEST_BIN` replaces it, which is how the
/// regression tests are shown to fail on the original implementation.
pub fn shell() -> PathBuf {
    std::env::var_os("PITOT_TEST_BIN")
        .map_or_else(|| env!("CARGO_BIN_EXE_pitot").into(), PathBuf::from)
}

pub struct Out {
    pub stdout: String,
    pub stderr: String,
    /// The exit code, or 128 plus the signal number.
    pub status: i32,
}

/// Runs a command with `input` on stdin, and fails if it takes too long.
pub fn run_command(mut cmd: Command, input: &[u8]) -> Out {
    let mut child = cmd
        .env("LC_ALL", "C")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let input = input.to_vec();
    std::thread::spawn(move || stdin.write_all(&input)); // may get EPIPE
    let stdout = drain(child.stdout.take().unwrap());
    let stderr = drain(child.stderr.take().unwrap());
    let status = wait_timeout(&mut child, Duration::from_secs(20));
    let text = |r: Receiver<Vec<u8>>| {
        let bytes: Vec<u8> = r.iter().flatten().collect();
        String::from_utf8_lossy(&bytes).into_owned()
    };
    Out {
        stdout: text(stdout),
        stderr: text(stderr),
        status,
    }
}

/// Feeds a script to the shell's standard input.
pub fn sh(script: impl AsRef<[u8]>) -> Out {
    run_command(Command::new(shell()), script.as_ref())
}

/// Like `sh`, with the flight recorder on.
pub fn sh_recorded(script: &str) -> Out {
    let mut cmd = Command::new(shell());
    cmd.env("PITOT_FLIGHT", "on");
    run_command(cmd, script.as_bytes())
}

fn wait_timeout(child: &mut Child, limit: Duration) -> i32 {
    let start = Instant::now();
    loop {
        if let Some(s) = child.try_wait().unwrap() {
            return s.code().unwrap_or_else(|| 128 + s.signal().unwrap());
        }
        if start.elapsed() > limit {
            let _ = child.kill();
            let _ = child.wait();
            panic!("timed out");
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Reads on a thread, giving up after 16 MiB so that a runaway shell fails the
/// test instead of filling memory.
fn drain(mut from: impl Read + Send + 'static) -> Receiver<Vec<u8>> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let mut total = 0;
        let mut buf = [0; 8192];
        while total < 16 << 20 {
            match from.read(&mut buf) {
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Ok(0) | Err(_) => break, // a closed pty gives EIO
                Ok(n) => {
                    total += n;
                    if tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });
    rx
}

/// An interactive shell on its own pseudo-terminal.
pub struct Pty {
    pub child: Child,
    pub home: tempfile::TempDir,
    master: File,
    output: Receiver<Vec<u8>>,
    /// Output received and not yet matched by `expect`.
    pending: String,
    /// All output so far, for failure messages.
    log: String,
}

const TIMEOUT: Duration = Duration::from_secs(10);

impl Pty {
    /// Starts the shell in an empty home directory and waits for its prompt.
    pub fn start() -> Pty {
        let home = tempfile::tempdir().unwrap();
        Pty::start_in(home, &[])
    }

    pub fn start_in(home: tempfile::TempDir, env: &[(&str, &str)]) -> Pty {
        let size = Winsize {
            ws_row: 50,
            ws_col: 200,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let pty = openpty(&size, None).unwrap();
        // Close-on-exec, so that the shell does not hold its own terminal open.
        let master_fd = pty.master.as_raw_fd();
        assert_eq!(
            unsafe { libc::fcntl(master_fd, libc::F_SETFD, libc::FD_CLOEXEC) },
            0
        );
        let slave = File::from(pty.slave);
        let mut cmd = Command::new(shell());
        cmd.current_dir(home.path())
            .env("HOME", home.path())
            .env("TERM", "xterm")
            .env("LC_ALL", "C")
            .env_remove("PITOT_FLIGHT")
            .env_remove("PITOT_HISTORY")
            .envs(env.iter().copied())
            .stdin(slave.try_clone().unwrap())
            .stdout(slave.try_clone().unwrap())
            .stderr(slave);
        // SAFETY: setsid and ioctl are async-signal-safe.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                #[allow(clippy::cast_lossless, clippy::useless_conversion)]
                let rc = libc::ioctl(0, libc::TIOCSCTTY.into(), 0);
                if rc == 0 {
                    Ok(())
                } else {
                    Err(std::io::Error::last_os_error())
                }
            });
        }
        let child = cmd.spawn().unwrap();
        drop(cmd); // closes this process's copies of the terminal
        let master = File::from(pty.master);
        let output = drain(master.try_clone().unwrap());
        let mut pty = Pty {
            child,
            home,
            master,
            output,
            pending: String::new(),
            log: String::new(),
        };
        pty.expect("$ ");
        pty
    }

    pub fn send(&mut self, bytes: &str) {
        self.master.write_all(bytes.as_bytes()).unwrap();
    }

    /// Types a line and presses Enter.
    pub fn line(&mut self, line: &str) {
        self.send(line);
        self.send("\r");
    }

    /// Waits for `text` in the output and returns what came before it.
    /// Note that the terminal echoes what is typed, so a command line that
    /// contains the expected text matches too early: type `echo o""k` and
    /// expect `ok`.
    pub fn expect(&mut self, text: &str) -> String {
        let start = Instant::now();
        loop {
            if let Some(i) = self.pending.find(text) {
                let before = self.pending[..i].to_string();
                self.pending.drain(..i + text.len());
                return before;
            }
            let left = TIMEOUT.saturating_sub(start.elapsed());
            match self.output.recv_timeout(left) {
                Ok(bytes) => {
                    let s = String::from_utf8_lossy(&bytes);
                    self.pending += &s;
                    self.log += &s;
                }
                Err(e) => {
                    let why = match e {
                        RecvTimeoutError::Timeout => "timed out",
                        RecvTimeoutError::Disconnected => "shell exited",
                    };
                    panic!("{why} waiting for {text:?}; output:\n{}", self.log);
                }
            }
        }
    }

    /// Runs a command line and returns everything it printed, using a marker
    /// that cannot match the echo of the typed line.
    pub fn run(&mut self, line: &str) -> String {
        self.line(&format!("{line}; echo '<'$?'>'"));
        self.expect("\r\n"); // the end of the echoed line
        let mut out = self.expect("<");
        let status = self.expect(">");
        self.expect("$ ");
        out += &format!("<{status}>");
        out.replace("\r\n", "\n")
    }

    pub fn wait_exit(&mut self) -> i32 {
        wait_timeout(&mut self.child, TIMEOUT)
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Polls until `check` passes, for state that changes asynchronously.
pub fn eventually(what: &str, mut check: impl FnMut() -> bool) {
    let start = Instant::now();
    while !check() {
        assert!(start.elapsed() < TIMEOUT, "never happened: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}
