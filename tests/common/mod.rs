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
use std::sync::{Mutex, PoisonError};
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

static STARTING: Mutex<()> = Mutex::new(());
const TIMEOUT: Duration = Duration::from_secs(10);

impl Pty {
    /// Starts the shell in an empty home directory and waits for its prompt.
    pub fn start() -> Pty {
        let home = tempfile::tempdir().unwrap();
        Pty::start_in(home, &[])
    }

    pub fn start_in(home: tempfile::TempDir, env: &[(&str, &str)]) -> Pty {
        let mut pty = Pty::start_with(home, env);
        pty.expect("$ ");
        pty
    }

    /// Does not wait for the prompt.
    pub fn start_with(home: tempfile::TempDir, env: &[(&str, &str)]) -> Pty {
        let size = Winsize {
            ws_row: 50,
            ws_col: 500, // wide enough that the line editor never wraps a line
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // The master side is close-on-exec, so that no shell holds a terminal
        // open. macOS cannot set that while opening, so the lock keeps other
        // tests from starting a shell in between, which would inherit it.
        let lock = STARTING.lock().unwrap_or_else(PoisonError::into_inner);
        let pty = openpty(&size, None).unwrap();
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
            .env_remove("XDG_STATE_HOME")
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
        drop(lock);
        drop(cmd); // closes this process's copies of the terminal
        let master = File::from(pty.master);
        let output = drain(master.try_clone().unwrap());
        Pty {
            child,
            home,
            master,
            output,
            pending: String::new(),
            log: String::new(),
        }
    }

    pub fn send(&mut self, bytes: &str) {
        self.master.write_all(bytes.as_bytes()).unwrap();
    }

    pub fn send_bytes(&mut self, bytes: &[u8]) {
        self.master.write_all(bytes).unwrap();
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
        self.line(&format!("{line}; echo '<''@'$?'@>'"));
        self.expect("\r\n"); // the end of the echoed line
        let mut out = self.expect("<@");
        let status = self.expect("@>");
        self.expect("$ ");
        out += &format!("<{status}>");
        out.replace("\r\n", "\n")
    }

    /// Presses Enter and returns what the shell printed before its new prompt,
    /// which is where it reports on jobs.
    pub fn enter(&mut self) -> String {
        self.send("\r");
        self.expect("$ ").replace("\r\n", "\n")
    }

    pub fn pid(&self) -> i32 {
        self.child.id().cast_signed()
    }

    /// The processes in the terminal's foreground group.
    pub fn foreground(&self) -> Vec<Process> {
        let all = processes();
        let group = all.iter().find(|p| p.pid == self.pid()).unwrap().tpgid;
        all.into_iter().filter(|p| p.pgid == group).collect()
    }

    /// The shell's own children, zombies included.
    pub fn children(&self) -> Vec<Process> {
        let mut all = processes();
        all.retain(|p| p.ppid == self.pid());
        all
    }

    /// Types a line and waits until all of `commands` run in the foreground,
    /// so that a key pressed next reaches them. Returns them in that order.
    pub fn start_job(&mut self, line: &str, commands: &[&str]) -> Vec<Process> {
        self.line(line);
        self.await_foreground(commands)
    }

    pub fn await_foreground(&mut self, commands: &[&str]) -> Vec<Process> {
        let start = Instant::now();
        loop {
            let group = self.foreground();
            let find = |c: &&str| group.iter().find(|p| p.command == **c).cloned();
            let found: Vec<Process> = commands.iter().filter_map(find).collect();
            if found.len() == commands.len() {
                return found;
            }
            if start.elapsed() > TIMEOUT {
                for bytes in self.output.try_iter() {
                    self.log += &String::from_utf8_lossy(&bytes);
                }
                let (jobs, log) = (self.children(), &self.log);
                panic!("{commands:?} not in the foreground\nchildren: {jobs:#?}\noutput:\n{log}");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Closes the terminal, as closing its window does.
    pub fn hang_up(&mut self) {
        // The reading thread has its own copy of the master side and is blocked
        // in `read`. The echo of one more character wakes it, and it ends when
        // it finds its receiver gone.
        self.output = channel().1;
        self.send("x");
        self.master = File::open("/dev/null").unwrap();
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

#[derive(Debug, Clone)]
pub struct Process {
    pub pid: i32,
    pub ppid: i32,
    pub pgid: i32,
    /// The foreground group of the terminal the process is on.
    pub tpgid: i32,
    pub stat: String,
    pub command: String,
}

/// All processes, from `ps` with options that Linux and macOS share.
pub fn processes() -> Vec<Process> {
    let out = Command::new("ps")
        .args(["-A", "-ww", "-o", "pid=", "-o", "ppid=", "-o", "pgid="])
        .args(["-o", "tpgid=", "-o", "stat=", "-o", "command="])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let parse = |line: &str| {
        let words: Vec<&str> = line.split_whitespace().collect();
        // Linux prints a missing id, such as that of a process that is just
        // going away, as 2^32 - 1.
        let n = |i: usize| words[i].parse().unwrap_or(-1);
        Process {
            pid: n(0),
            ppid: n(1),
            pgid: n(2),
            tpgid: n(3),
            stat: words[4].to_string(),
            command: words[5..].join(" "),
        }
    };
    text.lines().map(parse).collect()
}

pub fn is_alive(pid: i32) -> bool {
    let running = |p: &Process| p.pid == pid && !p.stat.starts_with('Z');
    processes().iter().any(running)
}

/// Polls until `check` passes, for state that changes asynchronously.
pub fn eventually(what: &str, mut check: impl FnMut() -> bool) {
    let start = Instant::now();
    while !check() {
        assert!(start.elapsed() < TIMEOUT, "never happened: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}
