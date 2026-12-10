//! The destination and the line, exercised without touching the process-wide logger: a test builds
//! its own [`Sink`] and reads back what came out the other end.

use std::ffi::OsString;
use std::fmt::Write as _;
use std::io::Read as _;
use std::os::fd::{AsRawFd as _, FromRawFd as _};
use std::os::unix::fs::PermissionsExt as _;

use super::*;

/// An environment holding exactly the pairs given.
fn env<'a>(pairs: &'a [(&'static str, String)]) -> impl EnvLookup + use<'a> {
    move |name: &str| -> Option<OsString> {
        pairs
            .iter()
            .find(|(known, _)| *known == name)
            .map(|(_, value)| value.clone().into())
    }
}

/// A pipe, as the read and write ends of one.
fn pipe() -> (std::fs::File, std::fs::File) {
    let mut ends = [-1, -1];
    // Safety: `ends` is a live buffer of the two `int`s `pipe` fills.
    assert_eq!(unsafe { libc::pipe(ends.as_mut_ptr()) }, 0);
    // Safety: the number is a fresh descriptor this test now owns.
    let file = |fd| unsafe { std::fs::File::from_raw_fd(fd) };
    (file(ends[0]), file(ends[1]))
}

/// Everything written to the pipe so far. One read, because our lines are one `write` each and
/// reading to the end would block on the write end this test still holds.
fn drain(read_end: &mut std::fs::File) -> String {
    let mut buf = [0u8; 4096];
    let got = read_end.read(&mut buf).unwrap();
    String::from_utf8_lossy(&buf[..got]).into_owned()
}

#[test]
fn a_level_is_named_by_the_word_a_user_writes() {
    for level in Level::ALL {
        assert_eq!(Level::parse(level.as_str()), Some(level));
    }
    assert_eq!(Level::parse(" ERROR "), Some(Level::Error));
    assert_eq!(Level::parse("chatty"), None);
    assert_eq!(Level::parse(""), None);
}

#[test]
fn a_destination_keeps_its_level_and_everything_above_it() {
    let sink = Sink {
        descriptor: -1,
        level: Level::Warn,
    };
    assert!(sink.enabled(Level::Error));
    assert!(sink.enabled(Level::Warn));
    assert!(!sink.enabled(Level::Info));
    assert!(!sink.enabled(Level::Trace));
}

#[test]
fn an_unset_or_unreadable_level_falls_back_to_info() {
    let (_read_end, write_end) = pipe();
    let fd = write_end.as_raw_fd().to_string();
    for level in ["", "chatty"] {
        let sink = Sink::from_env(&env(&[
            (ENV_LOG_FD, fd.clone()),
            (ENV_LOG_LEVEL, level.to_owned()),
        ]))
        .unwrap();
        assert!(sink.enabled(Level::Info));
        assert!(!sink.enabled(Level::Debug));
    }
}

#[test]
fn naming_no_destination_installs_nothing() {
    assert!(Sink::from_env(&env(&[(ENV_LOG_LEVEL, "trace".to_owned())])).is_none());
    assert!(Sink::from_env(&env(&[])).is_none());
}

#[test]
fn a_line_names_the_process_and_the_level() {
    let (mut read_end, write_end) = pipe();
    let sink = Sink::from_env(&env(&[(ENV_LOG_FD, write_end.as_raw_fd().to_string())])).unwrap();

    sink.write(
        Level::Error,
        format_args!("{}: not a valid value", "SOME_VAR"),
    );

    // Safety: `getpid` reads the caller's own process and cannot fail.
    let pid = unsafe { libc::getpid() };
    assert_eq!(
        drain(&mut read_end),
        format!("libtimewarp[{pid}] error: SOME_VAR: not a valid value\n")
    );
}

#[test]
fn a_line_below_the_level_is_not_written() {
    let (mut read_end, write_end) = pipe();
    let sink = Sink::from_env(&env(&[
        (ENV_LOG_FD, write_end.as_raw_fd().to_string()),
        (ENV_LOG_LEVEL, "error".to_owned()),
    ]))
    .unwrap();

    sink.write(Level::Warn, format_args!("dropped"));
    sink.write(Level::Error, format_args!("kept"));

    assert!(drain(&mut read_end).ends_with("error: kept\n"));
}

/// The limit on this process's descriptor numbers, which is one past the highest it may hold.
fn descriptor_limit() -> c_int {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // Safety: `limit` is a live, correctly typed buffer.
    let read = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) };
    assert_eq!(read, 0);
    c_int::try_from(limit.rlim_cur).unwrap_or(c_int::MAX)
}

/// Whether `named` can be duplicated to a number at or above `floor` right now.
fn room_from(named: c_int, floor: c_int) -> bool {
    // Safety: the call takes two numbers, and a floor past the limit is refused.
    let probe = unsafe { libc::fcntl(named, libc::F_DUPFD_CLOEXEC, floor) };
    if probe >= 0 {
        // Safety: the probe is a descriptor this function just made and nothing else holds.
        unsafe { libc::close(probe) };
    }
    probe >= 0
}

#[test]
fn a_named_descriptor_is_written_through_a_private_copy() {
    let (mut read_end, write_end) = pipe();
    let named = write_end.as_raw_fd();
    let sink = Sink::from_env(&env(&[(ENV_LOG_FD, named.to_string())])).unwrap();

    assert_ne!(sink.descriptor(), named);
    // Out of the way of the numbers a program hands out, wherever the process has one free up
    // there. A copy is never closed, every case of this process that makes a destination keeps
    // one, and a limit of 1024 descriptors has one number at the floor for all of them.
    let floor = private_fd_floor();
    assert!(
        sink.descriptor() >= floor || !room_from(named, floor),
        "the copy is {} with a number free at or above {floor}",
        sink.descriptor()
    );

    // The program closes the number it handed us and could now reuse it for a data file.
    drop(write_end);
    sink.write(Level::Error, format_args!("late"));

    assert!(drain(&mut read_end).ends_with("error: late\n"));
}

#[test]
fn a_private_copy_takes_the_lowest_number_free_at_or_above_its_floor() {
    let (_read_end, write_end) = pipe();
    let named = write_end.as_raw_fd();
    // Past every number this process has handed out, and well short of its limit, so the process
    // has numbers free from here up whatever the other cases hold.
    let floor = (descriptor_limit() / 2).min(2048);
    assert!(floor > named, "the limit leaves no room to tell a floor by");

    let copy = dup_from(named, floor).expect("the descriptor is open");
    // Safety: the copy is a descriptor this case just made and nothing else holds.
    unsafe { libc::close(copy) };
    assert!(copy >= floor, "the copy is {copy}, below the floor {floor}");
}

#[test]
fn a_private_copy_with_no_number_free_at_its_floor_takes_the_lowest_there_is() {
    let (_read_end, write_end) = pipe();
    let named = write_end.as_raw_fd();
    // No descriptor may have the number the limit names, or any past it.
    let floor = descriptor_limit();
    if floor == c_int::MAX {
        // A process with no limit has a number free at every floor.
        return;
    }
    assert!(!room_from(named, floor));

    let copy = dup_from(named, floor).expect("the descriptor is open");
    // Safety: the copy is a descriptor this case just made and nothing else holds.
    unsafe { libc::close(copy) };
    assert!(
        (0..floor).contains(&copy) && copy != named,
        "the copy is {copy}"
    );
}

#[test]
fn a_descriptor_that_is_not_open_has_no_private_copy() {
    // Past any limit a process has, so no descriptor is open under it.
    assert_eq!(dup_from(c_int::MAX, 0), None);
}

#[test]
fn a_descriptor_wins_over_a_path() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("log");
    let (mut read_end, write_end) = pipe();

    let sink = Sink::from_env(&env(&[
        (ENV_LOG_FD, write_end.as_raw_fd().to_string()),
        (ENV_LOG, path.to_string_lossy().into_owned()),
    ]))
    .unwrap();
    sink.write(Level::Error, format_args!("to the descriptor"));

    assert!(drain(&mut read_end).ends_with("error: to the descriptor\n"));
    assert!(!path.exists(), "the path was opened as well");
}

#[test]
fn a_descriptor_that_is_not_open_falls_back_to_the_path_and_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("log");

    let sink = Sink::from_env(&env(&[
        (ENV_LOG_FD, "4096".to_owned()),
        (ENV_LOG, path.to_string_lossy().into_owned()),
    ]))
    .unwrap();
    sink.write(Level::Error, format_args!("the line after it"));

    let written = std::fs::read_to_string(&path).unwrap();
    let mut lines = written.lines();
    assert!(
        lines
            .next()
            .unwrap()
            .ends_with("LIBTIMEWARP_LOG_FD: not an open descriptor")
    );
    assert!(lines.next().unwrap().ends_with("error: the line after it"));
}

#[test]
fn a_path_is_appended_to_and_created_private() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("log");
    let vars = [(ENV_LOG, path.to_string_lossy().into_owned())];

    Sink::from_env(&env(&vars))
        .unwrap()
        .write(Level::Error, format_args!("first"));
    Sink::from_env(&env(&vars))
        .unwrap()
        .write(Level::Error, format_args!("second"));

    let written = std::fs::read_to_string(&path).unwrap();
    assert_eq!(written.lines().count(), 2, "{written}");
    assert!(written.contains("first") && written.contains("second"));

    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "{mode:o}");
}

#[test]
fn a_path_that_is_a_symlink_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("target");
    let link = dir.path().join("link");
    std::fs::write(&target, "").unwrap();
    std::os::unix::fs::symlink(&target, &link).unwrap();

    assert!(Sink::from_env(&env(&[(ENV_LOG, link.to_string_lossy().into_owned())])).is_none());
}

#[test]
fn a_fifo_nobody_reads_is_no_destination_rather_than_a_wait() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("log");
    let c_path = CString::new(path.as_os_str().as_bytes()).unwrap();
    // Safety: `c_path` is a live NUL-terminated path in a directory of ours.
    assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);

    let named = path.to_string_lossy().into_owned();
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        sender
            .send(Sink::from_env(&env(&[(ENV_LOG, named)])).is_none())
            .ok();
    });
    // An open that waited for a reader would still be waiting long after this.
    let refused = receiver.recv_timeout(std::time::Duration::from_secs(10));
    assert_eq!(
        refused,
        Ok(true),
        "the open waited for a reader, or took the FIFO"
    );
}

#[test]
fn a_long_message_is_cut_at_the_cap() {
    let mut line = Line::new();
    for _ in 0..line::CAPACITY {
        let _ = write!(line, "x");
    }

    let bytes = line.finish();
    assert_eq!(bytes.len(), line::CAPACITY);
    assert_eq!(bytes.last(), Some(&b'\n'));
}

#[test]
fn a_cut_never_lands_inside_a_character() {
    let mut line = Line::new();
    // Two bytes each, so the cap falls in the middle of one of them.
    for _ in 0..line::CAPACITY {
        let _ = write!(line, "é");
    }

    let bytes = line.finish();
    assert_eq!(bytes.len(), line::CAPACITY - 1);
    assert_eq!(bytes.last(), Some(&b'\n'));
    assert!(std::str::from_utf8(bytes).is_ok());
}

#[test]
fn a_cut_line_is_a_prefix_of_its_message() {
    let mut line = Line::new();
    // Two bytes short of full, so a three-byte character does not fit and a one-byte piece
    // written after it would.
    let head = "x".repeat(line::CAPACITY - 3);
    for piece in [head.as_str(), "€", "y"] {
        let _ = line.write_str(piece);
    }

    assert_eq!(line.text(), head, "something past the cut went in");
    assert_eq!(line.finish().len(), line::CAPACITY - 2);
}

#[test]
fn a_line_that_fits_is_left_whole() {
    let mut line = Line::new();
    let _ = write!(line, "one {} three", 2);
    assert_eq!(line.text(), "one 2 three");
    assert_eq!(line.finish(), b"one 2 three\n");
}

#[test]
fn an_incident_is_reported_once_per_process() {
    let once = OncePerIncident::new();
    assert!(once.claim(7));
    assert!(!once.claim(7));
    assert!(!once.claim(7));

    // A different incident is its own line, and the one before it does not come back.
    assert!(once.claim(9));
    assert!(!once.claim(9));
    assert!(once.claim(7));
}

#[test]
fn the_word_an_incident_record_starts_at_is_not_an_incident() {
    assert!(!OncePerIncident::new().claim(0));
}
