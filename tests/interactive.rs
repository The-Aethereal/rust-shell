//! Signals and job control, tested on a real pseudo-terminal.

mod common;
use common::Pty;

#[test]
fn ctrl_c_ends_the_command_and_not_the_shell() {
    let mut p = Pty::start();
    p.line("sleep 30");
    std::thread::sleep(std::time::Duration::from_millis(200));
    p.send("\x03");
    p.expect("$ ");
    assert_eq!(p.run("echo alive"), "alive\n<0>");
}

#[test]
fn ctrl_z_then_jobs_bg_fg() {
    let mut p = Pty::start();
    p.line("sleep 30");
    std::thread::sleep(std::time::Duration::from_millis(200));
    p.send("\x1a");
    p.expect("Stopped");
    p.expect("$ ");
    assert!(p.run("jobs").contains("[1]+ Stopped    sleep 30"));
    p.run("bg");
    assert!(p.run("jobs").contains("[1]+ Running    sleep 30 &"));
    p.line("fg");
    p.expect("sleep 30\r\n");
    std::thread::sleep(std::time::Duration::from_millis(200));
    p.send("\x03");
    p.expect("$ ");
    assert_eq!(p.run("jobs"), "<0>");
    p.send("\x04");
    assert_eq!(p.wait_exit(), 0);
}
