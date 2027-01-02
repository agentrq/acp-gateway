//! Runs a program as a shell runs a job in the background: at a terminal that
//! another program has meanwhile.

#[cfg(unix)]
#[expect(
    clippy::zombie_processes,
    reason = "the program run in this one's place ends first"
)]
fn main() {
    use std::os::unix::process::CommandExt as _;
    use std::process::{Command, Stdio};

    let mut args = std::env::args_os().skip(1);
    let program = args.next().expect("a program to run");
    rustix::process::setsid().expect("a session of its own");
    rustix::process::ioctl_tiocsctty(std::io::stdin()).expect("its stdin is a terminal");
    // It ends with this session, whose terminal is then hung up.
    let front = Command::new("sleep")
        .arg("60")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .expect("a program to have the terminal");
    let front = rustix::process::Pid::from_child(&front);
    rustix::termios::tcsetpgrp(std::io::stdin(), front).expect("the terminal is given away");
    let failed = Command::new(program).args(args).exec();
    panic!("{failed}");
}

#[cfg(not(unix))]
fn main() {}
