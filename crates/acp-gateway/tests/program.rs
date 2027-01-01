//! The program itself: that it reads its command line and ends with its code.

use std::process::Command;

#[test]
fn the_program_prints_its_help() {
    let program = env!("CARGO_BIN_EXE_acp-gateway");
    let help = Command::new(program).arg("--help").output().unwrap();
    assert!(help.status.success());
    assert!(
        String::from_utf8(help.stdout)
            .unwrap()
            .starts_with("acp-gateway ")
    );
    assert_eq!(
        Command::new(program).output().unwrap().status.code(),
        Some(1)
    );
}
