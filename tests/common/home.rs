//! Set the environment before starting the test process, never while other threads can be reading it.
use std::path::PathBuf;
use std::process::Command;

/// Run this test alone with a fresh home. The parent owns cleanup, also when the test panics.
pub fn isolated(configure: impl FnOnce(&mut Command)) -> Option<PathBuf> {
    let thread = std::thread::current();
    let name = thread.name().expect("named test thread");
    if std::env::var("FH_TEST_ISOLATED").as_deref() == Ok(name) {
        let home = PathBuf::from(std::env::var_os("FREEHAND_HOME").unwrap());
        std::fs::write(home.join(".test-started"), name).unwrap();
        return Some(home);
    }
    let home = tempfile::tempdir().unwrap();
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", name, "--nocapture"]).env("FH_TEST_ISOLATED", name).env("FREEHAND_HOME", home.path());
    // Nothing in a test may reach the network.
    cmd.env("FREEHAND_CATALOG_SYNC", "off");
    configure(&mut cmd);
    let result = cmd.output().unwrap();
    assert!(
        result.status.success() && home.path().join(".test-started").exists(),
        "{name}: {}\n{}\n{}",
        result.status,
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr),
    );
    None
}
