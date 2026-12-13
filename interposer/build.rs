//! Decides which names of libSystem's this build can reach: the suffixed spellings it keeps on some
//! architectures, and the Mach counters a deployment target may predate. For FreeBSD it names the
//! symbol version five of the library's definitions carry.
//!
//! `x86_64` macOS carries suffixed spellings of some functions and aarch64 carries none. Naming a
//! missing symbol in the source fails the link, so each name is probed with the linker for the
//! target architecture first.

use std::path::PathBuf;
use std::process::{Command, Stdio};

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rustc-check-cfg=cfg(loom)");
    println!("cargo::rerun-if-env-changed=CC");
    println!("cargo::rustc-check-cfg=cfg({WIDE_STAT})");
    for (flag, _, _) in DARWIN_NAMES {
        println!("cargo::rustc-check-cfg=cfg({flag})");
    }

    darwin_names();
    freebsd_versions();
}

/// Names `FBSD_1.5` to the linker as a version node of the library, for the five definitions the
/// FreeBSD arm puts under it.
///
/// The script sits beside the anonymous one rustc lists the exports in. lld accepts the two
/// together and GNU ld rejects them, so on FreeBSD the library links with lld alone.
fn freebsd_versions() {
    if var("CARGO_CFG_TARGET_OS").as_deref() != Some("freebsd") {
        return;
    }
    let Some(out) = var("OUT_DIR") else {
        return;
    };
    let script = PathBuf::from(out).join("freebsd-versions.map");
    if std::fs::write(&script, "FBSD_1.5 {\n};\n").is_ok() {
        println!(
            "cargo::rustc-cdylib-link-arg=-Wl,--version-script={}",
            script.display()
        );
    }
}

/// The `cfg` set where the `stat` that fills the buffer this libc declares is spelled
/// `stat$INODE64`, and its three neighbors likewise: on `x86_64` only.
///
/// Set with no linker probe: the plain names also exist on `x86_64` and fill a narrower buffer of
/// another shape, so the rows bind the suffixed names or the link fails.
const WIDE_STAT: &str = "darwin_inode64";

/// The names of libSystem's that this build asks the linker about: the `cfg` each one sets, the
/// symbol itself, and the architecture it is expected on, or `None` for one expected on all.
///
/// `select$1050` is the conforming spelling, and `select$DARWIN_EXTSN` the one a program asking
/// for the Darwin extensions gets. `pselect$1050` is not listed: the `libc` crate binds it on
/// `x86_64`, so its row names it with no probe. `kevent_qos` is private to Apple, so the SDK may
/// not allow linking against it. The three Mach counters arrived later than `mach_absolute_time`,
/// so an older deployment target lacks them.
const DARWIN_NAMES: &[(&str, &str, Option<&str>)] = &[
    ("darwin_select_1050", "select$1050", Some("x86_64")),
    ("darwin_select_extsn", "select$DARWIN_EXTSN", Some("x86_64")),
    (
        "darwin_pselect_extsn",
        "pselect$DARWIN_EXTSN",
        Some("x86_64"),
    ),
    ("darwin_kevent_qos", "kevent_qos", None),
    (
        "darwin_mach_approximate_time",
        "mach_approximate_time",
        None,
    ),
    ("darwin_mach_continuous_time", "mach_continuous_time", None),
    (
        "darwin_mach_continuous_approximate_time",
        "mach_continuous_approximate_time",
        None,
    ),
];

/// Sets a `cfg` for every name of [`DARWIN_NAMES`] the target's own libSystem exports.
///
/// A missing name gets no row in the interpose table and no lookup, so the call goes unfaked. A
/// name missing on an architecture it is expected on produces a build warning.
fn darwin_names() {
    if var("CARGO_CFG_TARGET_OS").as_deref() != Some("macos") {
        return;
    }
    let Some(arch) = var("CARGO_CFG_TARGET_ARCH") else {
        return;
    };
    if arch == "x86_64" {
        println!("cargo::rustc-cfg={WIDE_STAT}");
    }
    let compilers = darwin_compilers();
    for (flag, symbol, expected) in DARWIN_NAMES {
        if compilers
            .iter()
            .any(|compiler| links(compiler, &arch, symbol))
        {
            println!("cargo::rustc-cfg={flag}");
        } else if expected.is_none_or(|only| only == arch) {
            println!("cargo::warning=libSystem for {arch} has no {symbol}, so it gets no row");
        }
    }
}

/// Which compilers to ask about libSystem, most specific first: the ones named for the target,
/// then `CC` or a bare `cc` on any host, because Apple's compiler targets either architecture.
fn darwin_compilers() -> Vec<String> {
    let target = var("TARGET").unwrap_or_default();
    let mut named = compilers(&target);
    if var("HOST").as_deref() != Some(target.as_str()) {
        named.push(var("CC").unwrap_or_else(|| "cc".to_owned()));
    }
    named
}

/// Whether `compiler` can link a reference to `symbol` against libSystem for `arch`.
///
/// The architecture is passed explicitly, because the suffixed spellings are `x86_64`'s and the
/// host may be the other architecture.
fn links(compiler: &str, arch: &str, symbol: &str) -> bool {
    let Some(out) = var("OUT_DIR") else {
        return false;
    };
    let dir = PathBuf::from(out);
    let source = dir.join("darwin-probe.c");
    // An asm label, because the suffixes are not characters a C identifier may hold. The address
    // is taken and answered so that nothing folds the reference away before the linker sees it.
    let probe = format!(
        "extern void named(void) __asm(\"_{symbol}\");\n\
         void *anchor(void) {{ return (void *)&named; }}\n\
         int main(void) {{ return anchor() == 0; }}\n"
    );
    if std::fs::write(&source, probe).is_err() {
        return false;
    }
    // A compiler setting may carry arguments of its own, as `CC="clang --target=..."` does.
    let mut words = compiler.split_whitespace();
    let Some(program) = words.next() else {
        return false;
    };
    Command::new(program)
        .args(words)
        .args(["-arch", clang_arch(arch), "-o"])
        .arg(dir.join("darwin-probe"))
        .arg(&source)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// clang's name for a cargo architecture: `aarch64` is `arm64` to Apple's tools.
const fn clang_arch(arch: &str) -> &str {
    if matches!(arch.as_bytes(), b"aarch64") {
        "arm64"
    } else {
        arch
    }
}

/// Which compilers to ask, most specific first, in the order the `cc` crate reads them.
///
/// A bare `cc` is listed for a native build alone: on a cross build it is the host's compiler.
fn compilers(target: &str) -> Vec<String> {
    let mut named = Vec::new();
    for name in [
        format!("CC_{target}"),
        format!("CC_{}", target.replace('-', "_")),
        "TARGET_CC".to_owned(),
    ] {
        println!("cargo::rerun-if-env-changed={name}");
        named.extend(var(&name));
    }
    if var("HOST").as_deref() == Some(target) {
        named.push(var("CC").unwrap_or_else(|| "cc".to_owned()));
    }
    named
}

/// One environment variable, empty read as unset the way every other setting of ours is.
fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}
