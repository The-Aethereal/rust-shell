//! The experiment that decided how the recorder captures data. It pushes the
//! same bytes from one process to another in different ways and prints the
//! throughput of each. Linux only, because `splice` and `tee` are.
//!
//! ```text
//! cargo run --release --example capture_modes            # 2000 MB per mode
//! cargo run --release --example capture_modes -- 500
//! ```

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("this experiment needs Linux: it compares splice(2) and tee(2)");
}

#[cfg(target_os = "linux")]
fn main() {
    linux::main();
}

#[cfg(target_os = "linux")]
mod linux {
    use nix::fcntl::{OFlag, SpliceFFlags, splice, tee};
    use nix::sys::memfd::{MFdFlags, memfd_create};
    use nix::sys::wait::wait;
    use nix::unistd::{ForkResult, fork, pipe2, read, write};
    use std::fs::File;
    use std::io::Write;
    use std::os::fd::OwnedFd;
    use std::time::Instant;

    const CHUNK: usize = 64 * 1024;
    const CAP: usize = 64 << 20;

    #[derive(Clone, Copy, Debug)]
    enum Mode {
        /// One pipe, no relay: the baseline.
        Direct,
        /// read + write, keeping nothing.
        Copy,
        /// read + write, keeping the first 64 MiB in memory. The one chosen.
        CopyKeepPrefix,
        /// read + write, keeping everything in memory.
        CopyKeepAll,
        /// read + write, keeping everything in a file on disk.
        CopyToDisk,
        /// splice, which moves pages without copying but cannot keep them.
        Splice,
        /// tee to the reader, then splice the same pages to a file on disk.
        TeeToDisk,
    }

    pub fn main() {
        let megabytes = std::env::args().nth(1).map_or(2000, |s| s.parse().unwrap());
        let modes = [
            Mode::Direct,
            Mode::Copy,
            Mode::CopyKeepPrefix,
            Mode::CopyKeepAll,
            Mode::Splice,
        ];
        println!("{megabytes} MB per run, MB/s, five rounds in rotation");
        table(&modes, megabytes);
        // Disks are far slower, so these get less data.
        let small = megabytes.div_ceil(20);
        println!("\n{small} MB per run, MB/s");
        table(&[Mode::Direct, Mode::CopyToDisk, Mode::TeeToDisk], small);
    }

    fn table(modes: &[Mode], megabytes: usize) {
        let total = megabytes * 1_000_000;
        let mut rates = vec![Vec::new(); modes.len()];
        for _ in 0..5 {
            for (rates, &mode) in rates.iter_mut().zip(modes) {
                #[allow(clippy::cast_precision_loss)]
                rates.push((megabytes as f64 / run(mode, total)) as u32);
            }
        }
        for (mut rates, mode) in rates.into_iter().zip(modes) {
            rates.sort_unstable();
            let name = format!("{mode:?}");
            println!("{name:<16} median {:>5}   all {rates:?}", rates[2]);
        }
    }

    fn run(mode: Mode, total: usize) -> f64 {
        let (r1, w1) = pipe2(OFlag::O_CLOEXEC).unwrap();
        let (r2, w2) = pipe2(OFlag::O_CLOEXEC).unwrap();
        let start = Instant::now();
        // SAFETY: this program has one thread.
        if let ForkResult::Child = unsafe { fork() }.unwrap() {
            drop((r1, r2, w2));
            let buf = vec![b'x'; CHUNK];
            let mut left = total;
            while left > 0 {
                left -= write(&w1, &buf[..left.min(CHUNK)]).unwrap();
            }
            std::process::exit(0);
        }
        drop(w1);
        let reader = match mode {
            Mode::Direct => r1.try_clone().unwrap(),
            _ => r2,
        };
        if let ForkResult::Child = unsafe { fork() }.unwrap() {
            drop((r1, w2));
            let mut buf = vec![0; CHUNK];
            while read(&reader, &mut buf).unwrap() > 0 {}
            std::process::exit(0);
        }
        drop(reader);
        relay(mode, r1, w2);
        while wait().is_ok() {}
        start.elapsed().as_secs_f64()
    }

    fn relay(mode: Mode, from: OwnedFd, to: OwnedFd) {
        let keep = match mode {
            Mode::CopyKeepPrefix => CAP,
            Mode::CopyKeepAll | Mode::CopyToDisk => usize::MAX,
            _ => 0,
        };
        let mut store: File = match mode {
            Mode::CopyToDisk | Mode::TeeToDisk => tempfile::tempfile().unwrap(),
            _ => memfd_create(c"x", MFdFlags::MFD_CLOEXEC).unwrap().into(),
        };
        let mut kept = 0;
        let mut buf = vec![0; CHUNK];
        let mut to = File::from(to);
        loop {
            match mode {
                Mode::Direct => return,
                Mode::Splice => {
                    let flags = SpliceFFlags::empty();
                    if splice(&from, None, &to, None, 1 << 20, flags).unwrap() == 0 {
                        return;
                    }
                }
                Mode::TeeToDisk => {
                    let mut left = tee(&from, &to, 1 << 20, SpliceFFlags::empty()).unwrap();
                    if left == 0 {
                        return;
                    }
                    while left > 0 {
                        let flags = SpliceFFlags::empty();
                        left -= splice(&from, None, &store, None, left, flags).unwrap();
                    }
                }
                _ => {
                    let n = read(&from, &mut buf).unwrap();
                    if n == 0 {
                        return;
                    }
                    to.write_all(&buf[..n]).unwrap();
                    if kept < keep {
                        store.write_all(&buf[..n]).unwrap();
                        kept += n;
                    }
                }
            }
        }
    }
}
