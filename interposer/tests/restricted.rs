//! The limit System Integrity Protection sets: a system binary such as `/bin/sh` is a restricted
//! process, so dyld ignores `DYLD_INSERT_LIBRARIES` for it and deletes every `DYLD_` variable from
//! its environment, and the subtree below it runs on genuine time.
//!
//! With the protection off, the shell passes the variables on and the cases return early.
#![cfg(target_os = "macos")]
#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    dead_code,
    reason = "test support: a failed assumption should fail the test loudly, and not every helper \
              is used by every case"
)]
#![expect(
    clippy::print_stderr,
    reason = "a machine that restricts nothing says the cases went unexercised, rather than \
              passing quietly"
)]

mod harness;

use std::process::Command;

use harness::{HOUR, Run, session_files};

/// Whether the shell is a restricted process here: a restricted shell loses a `DYLD_` variable
/// before reading it. dyld acts on no variable of the probe's name, so nothing is loaded.
fn the_shell_is_restricted() -> bool {
    let output = Command::new("/bin/sh")
        .args(["-c", "printf %s \"${DYLD_TIMEWARP_PROBE-}\""])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("DYLD_TIMEWARP_PROBE", "kept")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "the shell ended with {}",
        output.status
    );
    let restricted = output.stdout.is_empty();
    if !restricted {
        eprintln!(
            "the shell kept a DYLD_ variable, so System Integrity Protection is off here and there \
             is no limit for this case to pin"
        );
    }
    restricted
}

/// The wrapper that loses the session: the shell, which is protected and so restricted.
fn shell() -> Vec<String> {
    vec!["/bin/sh".to_owned(), "-c".to_owned()]
}

#[test]
fn a_target_below_bin_sh_reads_the_genuine_clock() {
    if !the_shell_is_restricted() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    // Run directly, the same target under the same settings is faked.
    let direct = Run::prog("probe")
        .session_dir(dir.path())
        .env("LIBTIMEWARP_SHIFT", "-2h")
        .run();
    direct.assert_wall_clock("probe", -2 * HOUR);

    let through = Run::prog("probe")
        .session_dir(dir.path())
        .env("LIBTIMEWARP_SHIFT", "-2h")
        .through(&shell())
        .run();

    through.assert_wall_clock("probe", 0);
    assert_eq!(
        through.get("probe.shared"),
        "",
        "the shell was faked after all, so this limit has gone away"
    );
    // The only session file is the direct run's: neither the shell nor the target made one.
    assert_eq!(session_files(dir.path()).len(), 1);
}

#[test]
fn the_session_a_parent_named_survives_and_nothing_below_reads_it() {
    if !the_shell_is_restricted() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let direct = Run::prog("probe")
        .session_dir(dir.path())
        .env("LIBTIMEWARP_SHIFT", "-2h")
        .run();
    let session = direct.get("probe.shared").to_owned();
    assert!(!session.is_empty());

    let through = Run::prog("probe")
        .session_dir(dir.path())
        .env("LIBTIMEWARP__SHARED_FILE", &session)
        .through(&shell())
        .run();

    // Only `DYLD_` variables are pruned, so the session path survives, but nothing reads it.
    assert_eq!(through.get("probe.shared"), session);
    through.assert_wall_clock("probe", 0);
    assert_eq!(session_files(dir.path()).len(), 1);
}
