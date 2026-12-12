//! Process boundary shared by the wallet and reorg regtest drills.

use std::fs;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const CHILD: &str = "FLUXD_REGTEST_CRASH_CHILD";

pub(crate) fn run_child(exercise: fn(&Path, &str)) {
    let Some(name) = std::env::var_os(CHILD) else {
        return;
    };
    // The child may only create a new node inside the parent's scratch directory.
    let cwd = std::env::current_dir().unwrap();
    assert_eq!(cwd.file_name().unwrap(), name);
    assert_eq!(
        cwd.parent().unwrap(),
        std::env::temp_dir().canonicalize().unwrap()
    );
    let case = fs::read_to_string("case").unwrap();
    let dir = Path::new("node");
    fs::create_dir(dir).unwrap();
    exercise(dir, &case);
    panic!("child missed crash point {case}");
}

pub(crate) fn pause() -> ! {
    fs::File::create_new("ready").unwrap();
    // Block inside the operation. EOF also releases us if the parent dies.
    std::io::stdin().read_line(&mut String::new()).unwrap();
    panic!("parent closed pipe without killing child");
}

pub(crate) fn crash(scratch: &tempfile::TempDir, test: &str, case: &str) {
    let dir = scratch.path();
    fs::write(dir.join("case"), case).unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test])
        .current_dir(dir)
        .env(CHILD, dir.file_name().unwrap())
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let ready = dir.join("ready");
    let start = Instant::now();
    while !ready.is_file() && start.elapsed() < Duration::from_secs(120) {
        if let Some(status) = child.try_wait().unwrap() {
            panic!("child exited before {case}: {status}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let reached = ready.is_file();
    child.kill().unwrap();
    assert_eq!(child.wait().unwrap().signal(), Some(9));
    assert!(reached, "child timed out before {case}");
}
