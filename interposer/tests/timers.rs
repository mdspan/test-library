//! Timers: every timer the library takes over, measured against the genuine time it took to fire,
//! the family each one follows, what a query reports while a timer is armed, a timer armed for
//! less than its struct can carry once converted, and what a change landing after the arm
//! reaches, which is nothing.
//!
//! The lists below are this platform's own, and a timer the platform does not have is named on
//! none of them rather than skipped quietly.
//!
//! The target is linked against the library rather than preloading it, which is how it reaches the
//! genuine-clock symbol and measures itself without the clock under test.
#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    dead_code,
    reason = "test support: a failed assumption should fail the test loudly, and not every helper \
              is used by every case"
)]
#![expect(
    clippy::significant_drop_tightening,
    reason = "a transaction is consumed by `commit`, which is where its lock is released; the lint \
              does not see through a method taking `self` and suggests a drop that would not \
              compile"
)]

mod harness;

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use common::time::Family;
use controller::Controller;
use harness::{Reaped, Report, Run, Seen, calls_seen, only_session};

const MILLI: i64 = 1_000_000;

/// Every timer measured against an elapsed-time family: the ones created on a monotonic clock, and
/// the absolute expiries read on one.
///
/// One family covers both, because `CLOCK_MONOTONIC` belongs to Monotonic through FreeBSD 14.x and
/// to Boottime from 15.0, so the cases below move the two together.
#[cfg(target_os = "linux")]
const MONOTONIC_TIMERS: &[&str] = &[
    "timer_settime",
    "timer_absolute",
    "timerfd_relative",
    "timerfd_absolute",
    "timerfd_first",
    "timerfd_interval",
];

/// The same for FreeBSD, which has no timerfd.
#[cfg(target_os = "freebsd")]
const MONOTONIC_TIMERS: &[&str] = &["timer_settime", "timer_absolute"];

/// The same for macOS, which has neither a timerfd nor a POSIX timer, so nothing there is armed
/// against an elapsed clock at all: the three interval timers are the whole group.
#[cfg(target_os = "macos")]
const MONOTONIC_TIMERS: &[&str] = &[];

/// Every timer measured against the Realtime family: `ITIMER_REAL`, `alarm`, and the ones created
/// on the wall clock.
#[cfg(target_os = "linux")]
const REALTIME_TIMERS: &[&str] = &[
    "setitimer_real",
    "alarm",
    "timer_realtime",
    "timerfd_realtime",
];

/// The same for FreeBSD, without the timerfd.
#[cfg(target_os = "freebsd")]
const REALTIME_TIMERS: &[&str] = &["setitimer_real", "alarm", "timer_realtime"];

/// The same for macOS, whose two are the interval timer and the alarm it is armed through.
#[cfg(target_os = "macos")]
const REALTIME_TIMERS: &[&str] = &["setitimer_real", "alarm"];

/// Every timer measured against the Cpu family, which counts consumption rather than elapsed time.
const CPU_TIMERS: &[&str] = &["itimer_virtual"];

/// How much consumption a timer that counts it may be charged at once, and so how much sooner than
/// its share it may fire.
///
/// FreeBSD charges `ITIMER_VIRTUAL` and `ITIMER_PROF` a whole hardclock tick each time a tick finds
/// the thread running (`hardclock_itimer`), whatever the thread really consumed, and a FreeBSD guest
/// ticks at 100 Hz. A timer armed for two ticks of consumption can then fire just past the first,
/// half its share. Linux and macOS charge what was consumed.
const CPU_TICK: i64 = if cfg!(target_os = "freebsd") {
    10 * MILLI
} else {
    0
};

/// Every query answered in the units of an elapsed-time family.
#[cfg(target_os = "linux")]
const MONOTONIC_QUERIES: &[&str] = &["timer_gettime", "timerfd_gettime"];

/// The same for FreeBSD, without the timerfd.
#[cfg(target_os = "freebsd")]
const MONOTONIC_QUERIES: &[&str] = &["timer_gettime"];

/// The same for macOS, which has no timer to query on an elapsed clock.
#[cfg(target_os = "macos")]
const MONOTONIC_QUERIES: &[&str] = &[];

/// Every query answered in the units of the Realtime family, the old value an arm reports included.
const REALTIME_QUERIES: &[&str] = &["setitimer_old", "getitimer_real", "alarm_remaining"];

/// The library a system that has not folded the POSIX timers into libc keeps them in. macOS has
/// no such timers and no such library.
#[cfg(target_os = "macos")]
const EXTRA_LIBRARIES: &[&str] = &[];
#[cfg(not(target_os = "macos"))]
const EXTRA_LIBRARIES: &[&str] = &["-lrt"];

/// The program that arms every timer for one fake duration and reports the genuine time each took
/// to fire.
fn timers_program() -> PathBuf {
    harness::program_linked_with("timers", EXTRA_LIBRARIES)
}

/// The two elapsed families set together, which is what the cases below move rather than Monotonic
/// alone: `CLOCK_MONOTONIC` belongs to one of them through FreeBSD 14.x and to the other from 15.0,
/// and a timer created on it follows whichever one it is in. The wall clock is untouched either
/// way, which is what those cases are about.
fn elapsed_rate(rate: &str) -> Vec<(&str, &str)> {
    vec![
        ("LIBTIMEWARP_MONOTONIC_RATE", rate),
        ("LIBTIMEWARP_BOOTTIME_RATE", rate),
    ]
}

/// The families the one timer `timer_arm` arms follows: the two elapsed ones where it creates a
/// timer on the monotonic clock, and Realtime on a platform whose only timer is the wall-clock
/// interval timer.
#[cfg(target_os = "macos")]
const ARMED_FAMILIES: &[Family] = &[Family::Realtime];
#[cfg(not(target_os = "macos"))]
const ARMED_FAMILIES: &[Family] = &[Family::Monotonic, Family::Boottime];

/// The environment that gives every one of those families `rate`.
fn armed_rate(rate: &str) -> Vec<(&str, &str)> {
    ARMED_FAMILIES
        .iter()
        .map(|family| {
            let name: &str = match family {
                Family::Realtime => "LIBTIMEWARP_REALTIME_RATE",
                Family::Monotonic => "LIBTIMEWARP_MONOTONIC_RATE",
                _ => "LIBTIMEWARP_BOOTTIME_RATE",
            };
            (name, rate)
        })
        .collect()
}

/// One run of it, arming every timer for `base_millis` of faketime.
///
/// The CPU timer is left out unless the case asks for it, because it fires only once the run has
/// burned the consumption it was armed for, and only the cases that measure that are worth it.
fn timers(dir: &Path, base_millis: i64, env: &[(&str, &str)]) -> Report {
    run_timers(dir, base_millis, false, env)
}

/// The same, with the CPU timer.
fn timers_with_cpu(dir: &Path, base_millis: i64, env: &[(&str, &str)]) -> Report {
    run_timers(dir, base_millis, true, env)
}

/// The run itself, which the two above choose the CPU timer for.
fn run_timers(dir: &Path, base_millis: i64, cpu: bool, env: &[(&str, &str)]) -> Report {
    let mut run = Run::new(timers_program())
        .without_library()
        .session_dir(dir)
        .arg(base_millis.to_string())
        .arg(if cpu { "cpu" } else { "nocpu" });
    for (name, value) in env {
        run = run.env(name, value);
    }
    run.run()
}

/// Asserts that the timer under `key` took about `expected` genuine nanoseconds to fire, and says
/// whether it ran at all: a timer this system does not have reports nothing to measure.
///
/// The window is wide below and wider above, because a slow machine can only ever make a timer
/// later, and so can `leeway`, the most the kernel may defer the timer by. It still has to exclude
/// the duration the timer was armed for, which is what the cases below choose their rates and
/// durations to keep clear of.
///
/// `early` is how much sooner than the window's floor the kernel may fire the timer, which is
/// nothing but for a timer counting consumption on FreeBSD; see [`CPU_TICK`].
#[track_caller]
fn assert_fired(report: &Report, key: &str, expected: i64, leeway: i64, early: i64) -> bool {
    if report.nanos(&format!("{key}.available")) == 0 {
        return false;
    }
    let genuine = report.nanos(&format!("{key}.genuine"));
    let low = (expected * 3 / 5 - early).max(0);
    let high = expected * 2 + 60 * MILLI + leeway;
    assert!(
        (low..=high).contains(&genuine),
        "{key} fired after {} ms, which is not the {} ms it was armed for ({}..={} ms)",
        genuine / MILLI,
        expected / MILLI,
        low / MILLI,
        high / MILLI,
    );
    true
}

/// Asserts that the query under `key` reported about the fake duration the timer was armed for.
///
/// A query converts the genuine remaining back the way the arm converted, so the answer is the
/// duration the program asked for, less the little of it that has already run out. The window
/// excludes the genuine remaining itself, which is what a query that never converted would report.
#[track_caller]
fn assert_reported(report: &Report, key: &str) -> bool {
    if report.nanos(&format!("{key}.available")) == 0 {
        return false;
    }
    let fake = report.nanos(&format!("{key}.fake"));
    let remaining = report.nanos(&format!("{key}.remaining"));
    let low = fake / 3;
    let high = fake + 10 * MILLI;
    assert!(
        (low..=high).contains(&remaining),
        "{key} reported {} ms left of the {} ms it was armed for ({}..={} ms)",
        remaining / MILLI,
        fake / MILLI,
        low / MILLI,
        high / MILLI,
    );
    true
}

/// The genuine duration a fake one comes to at a rate of `numerator / denominator`.
fn owed(report: &Report, key: &str, numerator: i64, denominator: i64) -> i64 {
    report.nanos(&format!("{key}.fake")) * denominator / numerator
}

/// Asserts every timer of the run fired after what its own fake duration comes to at the rate the
/// family it follows is running, that every query answered in the program's own units, and that
/// every one of them was there to measure.
#[track_caller]
fn assert_every_timer(
    report: &Report,
    monotonic: (i64, i64),
    realtime: (i64, i64),
    cpu: Option<(i64, i64)>,
) {
    // A timer on elapsed time may fire as late as the kernel's leeway allows. One that counts
    // consumption is measured in the consumption itself, which no leeway reaches, and which some
    // kernels charge a tick at a time.
    let mut groups = vec![
        (MONOTONIC_TIMERS, monotonic, harness::TIMER_LEEWAY, 0),
        (REALTIME_TIMERS, realtime, harness::TIMER_LEEWAY, 0),
    ];
    if let Some(cpu) = cpu {
        groups.push((CPU_TIMERS, cpu, 0, CPU_TICK));
    }

    let mut measured = 0;
    for (keys, (numerator, denominator), leeway, early) in groups {
        for key in keys {
            let expected = owed(report, key, numerator, denominator);
            if assert_fired(report, key, expected, leeway, early) {
                measured += 1;
            }
        }
    }
    for keys in [MONOTONIC_QUERIES, REALTIME_QUERIES] {
        for key in keys {
            if assert_reported(report, key) {
                measured += 1;
            }
        }
    }
    let all = MONOTONIC_TIMERS.len()
        + REALTIME_TIMERS.len()
        + usize::from(cpu.is_some()) * CPU_TIMERS.len()
        + MONOTONIC_QUERIES.len()
        + REALTIME_QUERIES.len();
    assert_eq!(measured, all, "only {measured} timers ran of {all}");

    // A disarmed timer has nothing left, whatever the family is doing.
    assert_eq!(report.nanos("disarmed_real.remaining"), 0);
    assert_eq!(report.nanos("itimer_prof.armed"), 0);
}

#[test]
fn every_timer_fires_when_a_ten_times_clock_has_advanced_as_far_as_it_was_armed_for() {
    let dir = tempfile::tempdir().unwrap();
    // A bare rate covers Realtime, Monotonic and Boottime and leaves Cpu at real speed, so the CPU
    // timer of this run is the other half of the same rule.
    let report = timers_with_cpu(dir.path(), 500, &[("LIBTIMEWARP_RATE", "10")]);
    assert_every_timer(&report, (10, 1), (10, 1), Some((1, 1)));
}

#[test]
fn every_timer_stretches_when_the_clock_runs_slow() {
    let dir = tempfile::tempdir().unwrap();
    let report = timers(dir.path(), 50, &[("LIBTIMEWARP_RATE", "0.5")]);
    assert_every_timer(&report, (1, 2), (1, 2), None);
}

#[test]
fn without_a_session_every_timer_fires_after_exactly_what_it_was_armed_for() {
    let dir = tempfile::tempdir().unwrap();
    let report = timers(dir.path(), 50, &[("LIBTIMEWARP_KEEPER", "null")]);
    assert_every_timer(&report, (1, 1), (1, 1), None);
}

#[test]
fn a_monotonic_rate_reaches_the_timers_created_on_a_monotonic_clock_alone() {
    let dir = tempfile::tempdir().unwrap();
    let report = timers(dir.path(), 200, &elapsed_rate("20"));
    assert_every_timer(&report, (20, 1), (1, 1), None);
}

#[test]
fn a_wall_clock_rate_reaches_the_timers_that_follow_the_wall_clock_alone() {
    let dir = tempfile::tempdir().unwrap();
    // Two hundred fake milliseconds are ten genuine ones on the wall clock, whose window, the
    // kernel's leeway included, still ends short of the two hundred an unconverted timer takes.
    let report = timers(dir.path(), 200, &[("LIBTIMEWARP_REALTIME_RATE", "20")]);
    assert_every_timer(&report, (1, 1), (20, 1), None);
}

#[test]
fn a_cpu_rate_reaches_the_timers_that_count_consumption_alone() {
    let dir = tempfile::tempdir().unwrap();
    let report = timers_with_cpu(dir.path(), 100, &[("LIBTIMEWARP_CPU_RATE", "10")]);
    assert_every_timer(&report, (1, 1), (1, 1), Some((10, 1)));
}

#[test]
fn a_sleep_and_a_timer_armed_together_still_fire_together() {
    let dir = tempfile::tempdir().unwrap();
    let report = timers(dir.path(), 500, &[("LIBTIMEWARP_RATE", "10")]);

    assert_eq!(report.nanos("together.available"), 1);
    let expected = report.nanos("together.fake") / 10;
    let sleep = report.nanos("together.sleep");
    let timer = report.nanos("together.timer");
    assert!(
        (expected * 3 / 5..=expected * 2 + 60 * MILLI + harness::TIMER_LEEWAY).contains(&sleep),
        "the sleep woke after {} ms, not the {} ms it asked for",
        sleep / MILLI,
        expected / MILLI,
    );
    // The kernel may defer either of the two by its leeway without deferring the other.
    assert!(
        (timer - sleep).abs() <= 40 * MILLI + harness::TIMER_LEEWAY,
        "the sleep woke after {} ms and the timer fired after {} ms, so the two parted",
        sleep / MILLI,
        timer / MILLI,
    );
}

/// Starts `timer_arm` on a fake duration and waits until it says the arm is behind it.
fn arming(
    dir: &Path,
    fake_millis: i64,
    env: &[(&str, &str)],
) -> (Reaped, BufReader<std::process::ChildStdout>, i64) {
    let mut command = Command::new(harness::program_linked_with("timer_arm", EXTRA_LIBRARIES));
    command
        .arg(fake_millis.to_string())
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("LIBTIMEWARP_SESSION_DIR", dir)
        .stdout(Stdio::piped());
    for (name, value) in env {
        command.env(name, value);
    }
    let mut child = Reaped(command.spawn().unwrap());
    let mut printing = BufReader::new(child.0.stdout.take().unwrap());
    let mut disarmed = -1;
    let mut line = String::new();
    while !line.starts_with("armed=") {
        line.clear();
        assert!(
            printing.read_line(&mut line).unwrap() > 0,
            "the target left before it armed anything"
        );
        if let Some(value) = line.strip_prefix("disarmed=") {
            disarmed = value.trim().parse().unwrap();
        }
        if let Some(errno) = line.strip_prefix("refused=") {
            panic!("the target's arm was refused with errno {}", errno.trim());
        }
    }
    (child, printing, disarmed)
}

/// The one session a run made, as soon as it is there to attach to.
fn attach_to_session(dir: &Path) -> Controller {
    for _ in 0..1_000 {
        if let [path] = harness::session_files(dir).as_slice()
            && let Ok(controller) = Controller::attach(path)
        {
            return controller;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("no session appeared in {}", dir.display());
}

/// What the target reported when its timer fired, in genuine nanoseconds.
fn fired_after(child: &mut Child, printing: &mut BufReader<std::process::ChildStdout>) -> i64 {
    let mut line = String::new();
    while !line.starts_with("genuine=") {
        line.clear();
        assert!(
            printing.read_line(&mut line).unwrap() > 0,
            "the target left without reporting"
        );
    }
    assert!(child.wait().unwrap().success());
    line.trim_start_matches("genuine=").trim().parse().unwrap()
}

#[test]
fn a_rate_change_landing_after_the_arm_does_not_reach_the_timer() {
    let dir = tempfile::tempdir().unwrap();
    // One genuine second, at the rate the arm converted with. The rate below lands on the two
    // elapsed families alone.
    let (mut child, mut printing, _) = arming(dir.path(), 1_000, harness::separate_family_rates());
    let controller = attach_to_session(dir.path());

    let mut transaction = controller.begin().unwrap();
    for &family in ARMED_FAMILIES {
        transaction.set_rate(family, 100.0).unwrap();
    }
    transaction.commit().unwrap();

    let genuine = fired_after(&mut child.0, &mut printing);
    assert!(
        (700 * MILLI..=2_500 * MILLI).contains(&genuine),
        "the timer fired after {} ms, so the rate change reached it",
        genuine / MILLI,
    );
}

#[test]
fn a_frozen_clock_holds_a_timer_and_thawing_does_not_release_it() {
    let dir = tempfile::tempdir().unwrap();
    let (mut child, _printing, disarmed) = arming(dir.path(), 50, &armed_rate("0"));

    // A disarm is a disarm under a freeze too: the timer with nothing left reports nothing left
    // rather than the longest duration there is.
    assert_eq!(disarmed, 0);

    // A frozen clock never advances, so the timer is owed the longest genuine duration there is.
    // Fifty milliseconds of faketime is what it was armed for, and this is many times that.
    let controller = attach_to_session(dir.path());
    std::thread::sleep(std::time::Duration::from_millis(400));
    assert_eq!(child.0.try_wait().unwrap(), None, "the frozen timer fired");

    // And thawing does not reach it either: nothing re-plans a timer already armed. This is the
    // documented behaviour, so the case pins it rather than working around it.
    let mut transaction = controller.begin().unwrap();
    for &family in ARMED_FAMILIES {
        transaction.set_rate(family, 1.0).unwrap();
    }
    transaction.commit().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(400));
    assert_eq!(
        child.0.try_wait().unwrap(),
        None,
        "thawing released a timer the freeze had caught"
    );

    // Killing the process is the only exit, which is what the design says to expect, and the
    // guard does it once the case ends.
}

/// The interval timers `holds` arms: the wall-clock one under both of its names, and on macOS and
/// FreeBSD one of the two that count consumption. The kernels there refuse a field past a limit of
/// their own, far short of the longest duration a frozen family converts to. Linux takes any field,
/// and reads back a consumption timer armed for that longest duration as having nothing left.
#[cfg(target_os = "linux")]
const HELD_TIMERS: &[&str] = &["setitimer", "alarm"];
#[cfg(not(target_os = "linux"))]
const HELD_TIMERS: &[&str] = &["setitimer", "alarm", "setitimer_virtual"];

#[test]
fn a_frozen_clock_arms_every_interval_timer_however_little_its_kernel_takes() {
    let frozen = [("LIBTIMEWARP_RATE", "0"), ("LIBTIMEWARP_CPU_RATE", "0")];
    let mut held: Vec<_> = HELD_TIMERS
        .iter()
        .map(|call| (call, harness::hold(call, 50, &frozen)))
        .collect();
    for (call, timer) in &held {
        assert_eq!(
            timer.fact("armed.rc"),
            0,
            "{call} was refused with errno {}",
            timer.fact("armed.errno")
        );
        // A timer that was not armed has nothing left, and `alarm` hears nothing of one either.
        assert!(timer.fact("armed.left") > 0, "{call} armed nothing");
    }

    std::thread::sleep(std::time::Duration::from_millis(400));
    for (_, timer) in &mut held {
        timer.assert_holding("on a frozen clock");
    }

    // The longest a kernel takes is still years, so thawing reaches none of them.
    for (_, timer) in &held {
        let controller = attach_to_session(timer.dir.path());
        let mut transaction = controller.begin().unwrap();
        for family in [Family::Realtime, Family::Monotonic, Family::Boottime] {
            transaction.set_rate(family, 1.0).unwrap();
        }
        transaction.commit().unwrap();
    }
    std::thread::sleep(std::time::Duration::from_millis(400));
    for (_, timer) in &mut held {
        timer.assert_holding("after the thaw");
    }
}

#[cfg(not(target_os = "macos"))]
#[test]
fn a_frozen_clock_fires_a_timer_armed_for_a_deadline_already_past() {
    let dir = tempfile::tempdir().unwrap();
    let mut run = Run::new(harness::program_linked_with("timer_arm", EXTRA_LIBRARIES))
        .without_library()
        .session_dir(dir.path())
        .arg("50")
        .arg("past")
        .within(std::time::Duration::from_secs(30));
    for (name, value) in armed_rate("0") {
        run = run.env(name, value);
    }
    let report = run.run();

    // The expiry is behind what the clock shows, so no advance is left to wait for and the timer
    // fires at once, frozen clock or not.
    let genuine = report.nanos("genuine");
    assert!(
        genuine < 500 * MILLI,
        "the timer fired after {} ms for a deadline already past",
        genuine / MILLI
    );
}

/// Every timer `short_timers` arms to fire, this platform's own.
#[cfg(target_os = "linux")]
const SHORT_TIMERS: &[&str] = &[
    "setitimer_real",
    "itimer_prof",
    "timer_settime",
    "timerfd_settime",
];

/// The same for FreeBSD, without the timerfd.
#[cfg(target_os = "freebsd")]
const SHORT_TIMERS: &[&str] = &["setitimer_real", "itimer_prof", "timer_settime"];

/// The same for macOS, whose timers are the interval timers alone.
#[cfg(target_os = "macos")]
const SHORT_TIMERS: &[&str] = &["setitimer_real", "itimer_prof"];

/// Every query of a short interval `short_timers` makes, the old value an arm reports included.
#[cfg(target_os = "linux")]
const SHORT_INTERVALS: &[&str] = &[
    "getitimer",
    "setitimer_old",
    "timer_gettime",
    "timerfd_gettime",
];

/// The same for FreeBSD, without the timerfd.
#[cfg(target_os = "freebsd")]
const SHORT_INTERVALS: &[&str] = &["getitimer", "setitimer_old", "timer_gettime"];

/// The same for macOS, without the POSIX timer either.
#[cfg(target_os = "macos")]
const SHORT_INTERVALS: &[&str] = &["getitimer", "setitimer_old"];

/// One run of `short_timers`, arming each timer for `units` of the least its struct can name, and
/// `alarm(1)` beside them when `alarm` says so.
fn short_timers(dir: &Path, units: i64, alarm: bool, env: &[(&str, &str)]) -> Report {
    run_short_timers(dir, units, alarm.then_some("alarm"), env)
}

/// One run of `short_timers` with the timers that carry a `timespec` alone, each armed for
/// `nanos` nanoseconds.
fn short_spec_timers(dir: &Path, nanos: i64, env: &[(&str, &str)]) -> Report {
    run_short_timers(dir, nanos, Some("specs"), env)
}

fn run_short_timers(dir: &Path, units: i64, mode: Option<&str>, env: &[(&str, &str)]) -> Report {
    let mut run = Run::new(harness::program_linked_with(
        "short_timers",
        EXTRA_LIBRARIES,
    ))
    .without_library()
    .session_dir(dir)
    .arg(units.to_string());
    if let Some(mode) = mode {
        run = run.arg(mode);
    }
    for (name, value) in env {
        run = run.env(name, value);
    }
    run.run()
}

/// The environment that gives every family `rate`, the Cpu one included.
const fn every_rate(rate: &str) -> [(&str, &str); 2] {
    [("LIBTIMEWARP_RATE", rate), ("LIBTIMEWARP_CPU_RATE", rate)]
}

/// Asserts every timer of a run fired, `extra` beside this platform's own, and every interval it
/// queried read as one.
#[track_caller]
fn assert_still_armed(report: &Report, extra: &[&str]) {
    for key in SHORT_TIMERS.iter().chain(extra) {
        assert_eq!(
            report.nanos(&format!("{key}.available")),
            1,
            "{key} did not run"
        );
        assert_eq!(
            report.nanos(&format!("{key}.fired")),
            1,
            "{key} never fired, so the arm disarmed it"
        );
    }
    for key in SHORT_INTERVALS {
        assert_eq!(
            report.nanos(&format!("{key}.available")),
            1,
            "{key} did not run"
        );
        let interval = report.nanos(&format!("{key}.interval"));
        assert!(
            interval > 0,
            "{key} read an interval of {interval} ns, a timer that does not repeat"
        );
    }
}

#[test]
fn a_timer_armed_for_the_least_its_struct_names_still_fires_on_a_clock_twice_as_fast() {
    let dir = tempfile::tempdir().unwrap();
    // Half a nanosecond and half a microsecond, which neither struct can carry.
    let report = short_timers(dir.path(), 1, false, &every_rate("2"));
    assert_still_armed(&report, &[]);
}

#[test]
fn a_timer_armed_for_under_a_millisecond_still_fires_on_a_clock_a_thousand_times_as_fast() {
    let dir = tempfile::tempdir().unwrap();
    // 999 fake microseconds in a `timeval` are 999 genuine nanoseconds, and 999 fake nanoseconds
    // in a `timespec` are under one.
    let report = short_timers(dir.path(), 999, false, &every_rate("1000"));
    assert_still_armed(&report, &[]);
}

#[test]
fn an_alarm_of_a_second_still_fires_on_a_clock_millions_of_times_as_fast() {
    let dir = tempfile::tempdir().unwrap();
    // A fake second is half a genuine microsecond.
    let report = short_timers(dir.path(), 1, true, &every_rate("2000000"));
    assert_still_armed(&report, &["alarm"]);
}

/// The queries of `short_timers` that answer in a `timespec`, which carries an interval to the
/// nanosecond.
#[cfg(target_os = "linux")]
const NANOSECOND_INTERVALS: &[&str] = &["timer_gettime", "timerfd_gettime"];

/// The same for FreeBSD, without the timerfd.
#[cfg(target_os = "freebsd")]
const NANOSECOND_INTERVALS: &[&str] = &["timer_gettime"];

/// macOS has no timer that answers in a `timespec`.
#[cfg(target_os = "macos")]
const NANOSECOND_INTERVALS: &[&str] = &[];

#[test]
fn an_interval_reads_back_as_the_program_set_it_on_a_slow_clock() {
    let dir = tempfile::tempdir().unwrap();
    // Fifty fake milliseconds and a nanosecond at 0.3 are no whole number of genuine nanoseconds,
    // so the arm rounds them, and the kernel's count of what it was handed converts back to what
    // the program set. Long enough that FreeBSD, which raises an interval shorter than a tick of
    // its clock to one, keeps the interval it is handed.
    let asked = 50_000_001;
    let report = short_spec_timers(dir.path(), asked, &every_rate("0.3"));
    for key in NANOSECOND_INTERVALS {
        assert_eq!(
            report.nanos(&format!("{key}.interval")),
            asked,
            "{key} read back another interval than the one it was armed with"
        );
    }
}

#[test]
fn a_short_interval_still_reads_as_one_on_a_slow_clock() {
    let dir = tempfile::tempdir().unwrap();
    // A fake microsecond of interval is a few genuine ones, and what the kernel reads back of
    // those converts to fake nanoseconds that are no whole number of microseconds, and may be
    // fewer than one.
    let report = short_timers(dir.path(), 1, false, &every_rate("0.3"));
    assert_still_armed(&report, &[]);
}

/// What `repeating` reports in `mode`: under the library with `env`, or with no library at all
/// where `env` is `None`.
fn repeating(dir: &Path, mode: &str, env: Option<&[(&str, &str)]>) -> Report {
    let mut run = Run::new(harness::program_with("repeating", EXTRA_LIBRARIES))
        .arg(mode)
        .session_dir(dir)
        .within(std::time::Duration::from_secs(60));
    match env {
        Some(env) => {
            for (name, value) in env {
                run = run.env(name, value);
            }
        }
        None => run = run.without_library(),
    }
    run.run()
}

#[test]
fn a_repeating_timer_whose_start_has_passed_counts_the_periods_it_missed() {
    let dir = tempfile::tempdir().unwrap();
    let alone = repeating(dir.path(), "missed", None);
    let keys: Vec<String> = alone.under("").into_iter().map(|(key, _)| key).collect();
    for key in &keys {
        assert!(
            alone.nanos(key) > 1,
            "{key} counted no missed period:\n{}",
            alone.stdout
        );
    }
    // No session setting, and a clock ten times as fast and one half as fast: the start is ten and
    // a half of the program's periods back on each.
    for env in [&[][..], &every_rate("10")[..], &every_rate("0.5")[..]] {
        let faked = repeating(dir.path(), "missed", Some(env));
        for key in &keys {
            assert_eq!(faked.get(key), alone.get(key), "{key} under {env:?}");
        }
    }
}

#[test]
fn a_disarmed_timer_reads_back_the_interval_it_was_disarmed_with() {
    let dir = tempfile::tempdir().unwrap();
    let alone = repeating(dir.path(), "disarm", None);
    // A second at a rate of four is a whole number of genuine microseconds, so the interval timers'
    // `timeval` carries it exactly.
    let faked = repeating(dir.path(), "disarm", Some(&every_rate("4")));
    assert_eq!(faked.stdout, alone.stdout);
}

#[test]
fn a_hook_that_answers_an_arm_with_nothing_fires_the_timer_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let hook = harness::hook_library("timers_at_once");
    let report = short_timers(
        dir.path(),
        1,
        true,
        &[("LIBTIMEWARP_HOOK", &hook.display().to_string())],
    );
    assert_still_armed(&report, &["alarm"]);
}

#[test]
fn an_alarm_longer_than_the_platform_takes_gets_the_answer_the_platform_gives_it() {
    let dir = tempfile::tempdir().unwrap();
    let native = Run::new(harness::program_with("long_alarm", &[]))
        .without_library()
        .run();
    // A shift alone, so a second of alarm is a second of the kernel's timer.
    let faked = Run::new(harness::program_with("long_alarm", &[]))
        .session_dir(dir.path())
        .env("LIBTIMEWARP_SHIFT", "-2h")
        .run();

    // Linux arms it and hands every second back at the cancel. FreeBSD and macOS refuse that many
    // seconds, and their `alarm` answers the refusal itself.
    for key in ["alarm", "left"] {
        assert_eq!(faked.get(key), native.get(key), "{key}");
    }
}

/// Every arm of the timers group, the number the ABI gives it, and the clock the timer was created
/// on, which is the one the program named.
fn arm_calls() -> Vec<(&'static str, i64, i64)> {
    let monotonic = i64::from(libc::CLOCK_MONOTONIC);
    let realtime = i64::from(libc::CLOCK_REALTIME);
    let cpu = i64::from(libc::CLOCK_PROCESS_CPUTIME_ID);
    let mut calls = vec![
        ("setitimer on ITIMER_REAL", 300, realtime),
        ("setitimer on a CPU timer", 300, cpu),
        ("alarm", 302, realtime),
    ];
    if !cfg!(target_os = "macos") {
        calls.extend([
            ("timer_settime on a monotonic timer", 303, monotonic),
            ("timer_settime on a wall-clock timer", 303, realtime),
        ]);
    }
    if cfg!(target_os = "linux") {
        calls.extend([
            ("timerfd_settime on a monotonic timerfd", 305, monotonic),
            ("timerfd_settime on a wall-clock timerfd", 305, realtime),
        ]);
    }
    calls
}

/// Every query of the group, the same way.
fn query_calls() -> Vec<(&'static str, i64, i64)> {
    let monotonic = i64::from(libc::CLOCK_MONOTONIC);
    let realtime = i64::from(libc::CLOCK_REALTIME);
    let mut calls = vec![
        ("the old value setitimer reports", 300, realtime),
        ("getitimer", 301, realtime),
        ("the old value alarm reports", 302, realtime),
    ];
    if !cfg!(target_os = "macos") {
        calls.push(("timer_gettime", 304, monotonic));
    }
    if cfg!(target_os = "linux") {
        calls.push(("timerfd_gettime", 306, monotonic));
    }
    calls
}

#[test]
fn every_timer_reaches_the_hook_as_an_arm_or_a_query_with_its_familys_clock() {
    let dir = tempfile::tempdir().unwrap();
    let hook = harness::hook_library("clock_group");
    let report = timers(
        dir.path(),
        20,
        &[("LIBTIMEWARP_HOOK", &format!("{}@65536", hook.display()))],
    );
    assert_ne!(report.get("shared"), "");

    let session = only_session(dir.path());
    let seen = calls_seen(&session);
    assert!(!seen.is_empty(), "the hook was never reached");

    // An arm is a fake duration becoming a genuine one, on the clock of the family the timer
    // follows, and a query is the same clock in the other direction.
    for (what, func, clock) in arm_calls() {
        assert!(
            seen.contains(&Seen {
                func,
                kind: 3,
                clock
            }),
            "{what} did not reach the hook as function {func} on clock {clock}"
        );
    }
    for (what, func, clock) in query_calls() {
        assert!(
            seen.contains(&Seen {
                func,
                kind: 4,
                clock
            }),
            "{what} did not reach the hook as function {func} on clock {clock}"
        );
    }

    // And nothing reached it in any other shape, or under any other name. The clock reads beside
    // the arms are the absolute expiries asking what the timer's clock shows now, and the sleep is
    // the one a timer is armed beside. `timer_create` and `timerfd_create` read no time, so the
    // ABI gives them no number and they can never arrive here at all.
    let known: Vec<i64> = (1..=8)
        .chain([100])
        .chain(arm_calls().iter().map(|&(_, func, _)| func))
        .chain(query_calls().iter().map(|&(_, func, _)| func))
        .collect();
    for call in &seen {
        assert!(
            [1, 3, 4].contains(&call.kind),
            "{call:?} is neither a clock read, an arm, nor a query"
        );
        assert!(
            known.contains(&call.func),
            "{call:?} is a function nothing in this group calls"
        );
    }
}

// Timers whose clock the library learns when they are made, made in the numbers and the ways that
// test whether it still knows it when they are armed. Each is armed for an absolute expiry on its
// own clock, which a clock of the wrong family reads decades off or at once.

/// One run of the program that sets deadlines either side of the epoch, its first ones
/// `ahead_millis` past the wall clock, under the library with `env` or with no library at all.
#[cfg(not(target_os = "macos"))]
fn before_epoch(ahead_millis: i64, env: Option<&[(&str, &str)]>) -> Report {
    let dir = tempfile::tempdir().unwrap();
    let mut run = Run::new(harness::program_with("before_epoch", &["-pthread", "-lrt"]))
        .session_dir(dir.path())
        .arg(ahead_millis.to_string())
        .within(std::time::Duration::from_secs(60));
    match env {
        Some(env) => {
            for (name, value) in env {
                run = run.env(name, value);
            }
        }
        None => run = run.without_library(),
    }
    run.run()
}

/// The absolute timers a platform has, by the key `before_epoch` reports each under.
#[cfg(target_os = "linux")]
const ABSOLUTE_TIMERS: &[&str] = &["timer", "timerfd"];
#[cfg(target_os = "freebsd")]
const ABSOLUTE_TIMERS: &[&str] = &["timer"];

/// How far past the distance to its deadline a timer armed for an absolute expiry may say it has
/// left, when asked at once.
///
/// Linux counts what is left on the clock the program read its deadline from, so nothing. FreeBSD
/// through 14.x counts it from the time of the kernel's last tick (`getnanotime`), which lags that
/// clock by up to a tick, a hundredth of a second where the kernel runs as a guest; 15.0 reads the
/// clock itself. Two ticks, for a guest that takes one late.
#[cfg(target_os = "linux")]
const ABSOLUTE_QUERY_SLACK: i64 = 0;
#[cfg(target_os = "freebsd")]
const ABSOLUTE_QUERY_SLACK: i64 = 20 * MILLI;

#[cfg(not(target_os = "macos"))]
#[test]
fn a_wall_clock_set_before_1970_times_its_absolute_deadlines_and_timers() {
    const AHEAD_MS: i64 = 200;
    let report = before_epoch(
        AHEAD_MS,
        Some(&[("LIBTIMEWARP_TIME", "1960-01-01T00:00:00Z")]),
    );
    assert!(report.nanos("wall") < 0, "the wall clock reads past 1970");

    // Every deadline here is an instant before the epoch, which is where this clock reads.
    let expected = AHEAD_MS * MILLI;
    let on_time = expected * 3 / 5..=expected * 2 + 60 * MILLI;
    assert_eq!(report.nanos("ahead.sleep.rc"), 0, "{}", report.stdout);
    assert_eq!(report.nanos("ahead.cond.timed_out"), 1, "{}", report.stdout);
    for wait in ["sleep", "cond"] {
        let blocked = report.nanos(&format!("ahead.{wait}.blocked"));
        assert!(
            on_time.contains(&blocked),
            "{wait} blocked {} ms for a deadline {AHEAD_MS} ms ahead",
            blocked / MILLI
        );
    }
    for timer in ABSOLUTE_TIMERS {
        assert_eq!(
            report.nanos(&format!("ahead.{timer}.rc")),
            0,
            "{timer} refused a deadline ahead of its clock with errno {}",
            report.get(&format!("ahead.{timer}.errno"))
        );
        let left = report.nanos(&format!("ahead.{timer}.left"));
        assert!(
            left > 0 && left <= expected + ABSOLUTE_QUERY_SLACK,
            "{timer} has {left} ns left of {expected}"
        );
        // A second before 1970 is a decade ahead of this clock, so the arm stands.
        assert_eq!(report.nanos(&format!("past.{timer}.rc")), 0, "{timer}");
        assert!(report.nanos(&format!("past.{timer}.left")) > expected);
    }
}

#[cfg(not(target_os = "macos"))]
#[test]
fn a_deadline_before_the_epoch_gets_the_answer_the_platform_gives_it() {
    let genuine = before_epoch(20, None);
    let faked = before_epoch(20, Some(&[]));
    assert!(faked.nanos("wall") > 0, "the wall clock reads before 1970");

    let mut answers = vec!["past.sleep.rc".to_owned()];
    for timer in ABSOLUTE_TIMERS {
        answers.push(format!("past.{timer}.rc"));
        answers.push(format!("past.{timer}.errno"));
    }
    for key in answers {
        assert_eq!(
            faked.get(&key),
            genuine.get(&key),
            "{key} answers otherwise under the library"
        );
    }
}

#[cfg(not(target_os = "macos"))]
#[test]
fn a_timer_created_after_hundreds_were_deleted_fires_on_its_own_clock() {
    for (rate, env) in harness::object_settings() {
        let report = harness::clock_objects("timer_churn", 300, &env);
        harness::assert_on_time(
            &report,
            "timer_churn",
            harness::OBJECT_MILLIS * MILLI / rate,
        );
    }
}

#[cfg(not(target_os = "macos"))]
#[test]
fn a_timer_created_among_more_live_ones_than_the_library_keeps_fires_on_its_own_clock() {
    // Below the table's size and past it. FreeBSD allows a process 32 timers, so there the crowd
    // stops well short of either, and the case is the plain one.
    for count in [300, harness::PAST_THE_TABLE] {
        for (rate, env) in harness::object_settings() {
            let report = harness::clock_objects("timer_crowd", count, &env);
            harness::assert_on_time(
                &report,
                "timer_crowd",
                harness::OBJECT_MILLIS * MILLI / rate,
            );
            harness::assert_on_time(&report, "timer_crowd_wall", harness::OBJECT_MILLIS * MILLI);
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_timerfd_arms_on_its_own_clock_under_every_number_it_is_given() {
    for (rate, env) in harness::object_settings() {
        let report = harness::clock_objects("timerfd_numbers", 0, &env);
        for key in [
            "timerfd_dup",
            "timerfd_dup2",
            "timerfd_dup3",
            "timerfd_fcntl_dupfd",
            "timerfd_fcntl_dupfd_cloexec",
            "timerfd_after_close",
            "timerfd_relative",
        ] {
            harness::assert_on_time(&report, key, harness::OBJECT_MILLIS * MILLI / rate);
        }
        // A wall-clock timerfd on a number a monotonic one was made under.
        harness::assert_on_time(
            &report,
            "timerfd_renumbered",
            harness::OBJECT_MILLIS * MILLI,
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_timerfd_arm_and_query_cancel_no_thread_and_leave_errno_as_it_was() {
    let program = harness::program_with("timerfd_plain", &["-pthread"]);
    let dir = tempfile::tempdir().unwrap();
    let genuine = Run::new(program.clone()).without_library().run();
    let faked = Run::new(program)
        .session_dir(dir.path())
        .env("LIBTIMEWARP_RATE", "2")
        .run();
    for (how, report) in [("with no library", &genuine), ("under a session", &faked)] {
        for (key, expected) in [
            // Neither call is a cancellation point, so the thread runs past both.
            ("cancel.reached", 1),
            ("cancel.canceled", 1),
            // And neither writes `errno` when it succeeds, with no descriptor left to open.
            ("full.settime.rc", 0),
            ("full.settime.errno", 0),
            ("full.gettime.rc", 0),
            ("full.gettime.errno", 0),
            ("full.gettime.armed", 1),
        ] {
            assert_eq!(
                report.nanos(key),
                expected,
                "{key} {how}\n{}",
                report.stdout
            );
        }
    }
}
