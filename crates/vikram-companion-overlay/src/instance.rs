//! Which sphere is running, kept in the Vikram home.
//!
//! The file is `$VIKRAM_HOME/companion/pid`, beside [`crate::pin::FILE`] and under the same home
//! [`vikram_runtime::config::vikram_home`] resolves, so the overlay writes nothing outside the
//! operator's own state directory.
//!
//! # Why a file
//!
//! Three paths start the sphere: the `vikram companion` subcommand, the TUI `/settings` companion
//! row, and `vikram-companion-overlay` itself. Each of them used to know only the child it spawned,
//! so turning the companion off stopped that child at best and left a sphere started elsewhere on
//! screen with no way to name it. The record makes "which sphere is running" a fact any of them can
//! read.
//!
//! # One sphere
//!
//! [`claim`] is what keeps it at one. Before a new instance creates its surface it reads this
//! record, and when the pid in it is a live overlay that is not this process, it sends that pid
//! `SIGTERM` and replaces the record with its own. A second launch therefore terminates the first
//! on purpose; that is the single-sphere rule, not an accident. A pid the kernel has since handed
//! to an unrelated program is not an overlay and is left alone ([`live`]).
//!
//! # Release
//!
//! [`claim`] returns a [`Claim`] that owns a [`Release`] guard. Dropping it — on a normal return, on
//! an error return, or while unwinding out of a panic — deletes the record, but only while the file
//! still names this process. A record another instance has already claimed is never deleted by the
//! one it replaced.
//!
//! # Tolerance
//!
//! The record is a convenience, never a precondition. A missing file, an empty one, and one that
//! does not parse are all [`read`]'s `None`, and a home that cannot be written is one line on
//! stderr; nothing here can fail the run.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// The directory under the Vikram home, the same one [`crate::pin`] uses.
pub const DIR: &str = "companion";

/// The file inside that directory.
pub const FILE: &str = "pid";

/// What [`live`] looks for in a process's command line: the overlay's own name, or the `vikram`
/// CLI running its `companion` subcommand — `vikram companion` hosts the same surface in-process,
/// so its pid is a sphere too.
const PROCESS_NAME: &str = "vikram-companion-overlay";

/// The CLI binary that can host the companion in-process.
const CLI_NAME: &str = "vikram";

/// The `vikram` CLI's global flags that consume the next argument. Only these can sit between the
/// program name and the subcommand, so the scan for `companion` must step over their values —
/// `vikram --model companion` is a model named "companion" and the terminal, not the sphere.
const CLI_VALUE_FLAGS: &[&str] = &[
    "--model",
    "--base-url",
    "--workspace",
    "--permission",
    "--mode",
];

/// The record's path: `$VIKRAM_HOME/companion/pid`.
pub fn path() -> PathBuf {
    vikram_runtime::config::vikram_home().join(DIR).join(FILE)
}

/// Record this process's pid at [`path`], creating `$VIKRAM_HOME/companion` when it is not there
/// yet. Returns the file's path, for the one-line notes.
pub fn write() -> io::Result<PathBuf> {
    let path = path();
    write_at(&path, std::process::id())?;
    Ok(path)
}

/// The pid recorded at [`path`], when there is a usable one.
pub fn read() -> Option<u32> {
    read_at(&path())
}

/// Delete the record at [`path`]. A record that was never there is not an error: after this there
/// is no recorded instance, which is what the caller asked for.
pub fn clear() -> io::Result<()> {
    clear_at(&path())
}

/// Whether `pid` is a running sphere: `/proc/<pid>` exists and its command line is either the
/// overlay's own executable or the `vikram` CLI's `companion` subcommand — `vikram companion`
/// draws the same surface inside the `vikram` process, so its pid names a sphere exactly as the
/// standalone binary's does.
///
/// The command line is the point. A pid exists for as long as the kernel keeps it out of reuse, and
/// a record left behind by a killed instance may name a pid that some unrelated program now owns;
/// that program is alive, but it is not the sphere, and reporting it as one would make
/// [`claim`] kill it. A pid of `0` is never a process.
#[cfg(target_os = "linux")]
fn is_overlay_cmdline(bytes: &[u8]) -> bool {
    let text = String::from_utf8_lossy(bytes);
    let mut args = text.split('\0');
    let argv0 = args.next().unwrap_or("");
    // Match the executable's own name, not a substring of the whole command
    // line: a build directory named after this crate made the test binary look
    // like the overlay, and an editor with the checkout open would too.
    match Path::new(argv0).file_name().and_then(|name| name.to_str()) {
        Some(PROCESS_NAME) => true,
        Some(CLI_NAME) => cli_runs_companion(args),
        _ => false,
    }
}

/// Whether a `vikram` command line's first positional is the `companion` subcommand.
///
/// Only the global flags can precede it, and of those only [`CLI_VALUE_FLAGS`] take a value, so
/// the scan is exact rather than a substring check: `vikram chat companion` has `chat` first and
/// is the terminal, and `vikram --model companion` has no subcommand at all.
#[cfg(target_os = "linux")]
fn cli_runs_companion<'a>(args: impl Iterator<Item = &'a str>) -> bool {
    let mut args = args.filter(|arg| !arg.is_empty());
    while let Some(arg) = args.next() {
        if arg == "--" {
            // Everything after the separator is positional; the first is the subcommand.
            return args.next() == Some("companion");
        }
        if let Some(long) = arg.strip_prefix("--") {
            if !long.contains('=') && CLI_VALUE_FLAGS.contains(&arg) {
                args.next();
            }
            continue;
        }
        if arg.starts_with('-') {
            continue;
        }
        return arg == "companion";
    }
    false
}

#[cfg(target_os = "linux")]
pub fn live(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let proc = Path::new("/proc").join(pid.to_string());
    if !proc.exists() {
        return false;
    }
    match fs::read(proc.join("cmdline")) {
        Ok(bytes) => is_overlay_cmdline(&bytes),
        Err(_) => false,
    }
}

/// How long [`claim`] waits for a `SIGTERM`ed instance to disappear before proceeding
/// anyway. Bounded so an instance that ignores the signal delays a launch by at most
/// this, never indefinitely.
const REPLACED_GRACE: std::time::Duration = std::time::Duration::from_millis(500);

/// Poll [`live`] until `pid` is gone or [`REPLACED_GRACE`] elapses. Returns whether it
/// is gone. A pid that was never a sphere — or is already gone — returns at once.
fn wait_until_gone(pid: u32) -> bool {
    let started = std::time::Instant::now();
    while live(pid) {
        if started.elapsed() >= REPLACED_GRACE {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    true
}

/// Whether `pid` is a running overlay.
///
/// Outside Linux there is no `/proc` to compare a pid against: `std` offers no way to ask whether a
/// pid exists, and this crate takes no dependency to add one. The answer is therefore `false`, and
/// [`claim`] never replaces an instance on those hosts. The overlay itself is a wlroots layer-shell
/// client and only exists on Linux, so no sphere is missed.
#[cfg(not(target_os = "linux"))]
pub fn live(pid: u32) -> bool {
    let _ = pid;
    false
}

/// The record this process took over, and the guard that gives it back.
#[derive(Debug)]
pub struct Claim {
    /// The pid this claim sent `SIGTERM` to, when an earlier instance was live and the signal was
    /// accepted. `None` means nothing else was running, or it could not be stopped.
    pub replaced: Option<u32>,
    /// Clears the record on drop. Held for the run's lifetime.
    release: Release,
}

impl Claim {
    /// The pid this claim recorded for itself, which is the record [`Release`] will clear.
    pub fn pid(&self) -> u32 {
        self.release.pid
    }
}

/// Deletes the record on drop, and only while it still names `pid`.
///
/// A guard rather than a call at each return: [`crate::surface::run`] returns through `?` in a
/// dozen places, and a panic must not leave a pid behind that a later launch would treat as a
/// sphere. Dropping runs on all three paths.
#[derive(Debug)]
pub struct Release {
    path: PathBuf,
    pid: u32,
}

impl Drop for Release {
    fn drop(&mut self) {
        if let Err(error) = clear_if_ours(&self.path, self.pid) {
            eprintln!(
                "vikram-companion-overlay: cannot release the pid at {}: {error}",
                self.path.display()
            );
        }
    }
}

/// Take the record for this process, stopping a live overlay that is not us.
///
/// Reads the recorded pid; when it is [`live`] and is not this process, sends it `SIGTERM` and
/// remembers it in [`Claim::replaced`]. Then writes this process's pid. Every failure is tolerated:
/// a record that cannot be written is one line on stderr, and the run carries on without one.
pub fn claim() -> Claim {
    let path = path();
    let ours = std::process::id();
    let replaced = match read_at(&path) {
        Some(recorded) if recorded != ours && live(recorded) => {
            let stopped = std::process::Command::new("kill")
                .arg("-TERM")
                .arg(recorded.to_string())
                .status()
                .is_ok_and(|status| status.success());
            if !stopped {
                eprintln!(
                    "vikram-companion-overlay: cannot stop instance {recorded}, which may still be \
                     on screen"
                );
            } else {
                // Give the old surface a bounded moment to leave before ours is created,
                // so two spheres never share the screen (or the pin) at once.
                wait_until_gone(recorded);
            }
            stopped.then_some(recorded)
        }
        _ => None,
    };
    if let Err(error) = write_at(&path, ours) {
        eprintln!(
            "vikram-companion-overlay: cannot record the pid at {}: {error}",
            path.display()
        );
    }
    Claim {
        replaced,
        release: Release { path, pid: ours },
    }
}

/// Write `pid` to `path`, creating its directory when it is not there yet.
fn write_at(path: &Path, pid: u32) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, format!("{pid}\n"))
}

/// The pid in `path`, when the file exists and holds one. The pure half of [`read`], so the
/// tolerance rules can be tested without a disk.
fn parse(text: &str) -> Option<u32> {
    let pid: u32 = text.trim().parse().ok()?;
    (pid != 0).then_some(pid)
}

/// The pid recorded at `path`, tolerantly.
fn read_at(path: &Path) -> Option<u32> {
    parse(&fs::read_to_string(path).ok()?)
}

/// Delete `path`, treating a record that was never there as success.
fn clear_at(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Delete `path` only while it names `pid`.
///
/// A record another instance has already written is that instance's to release, not ours.
fn clear_if_ours(path: &Path, pid: u32) -> io::Result<()> {
    match read_at(path) {
        Some(recorded) if recorded == pid => clear_at(path),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static NEXT: AtomicU32 = AtomicU32::new(0);

    /// A unique, empty directory under the system temp dir, removed when the test ends. The home is
    /// passed explicitly, as in [`crate::pin`]'s tests, so the tests never read or write the
    /// operator's own `$VIKRAM_HOME`.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let unique = format!(
                "vikram-overlay-instance-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            let path = std::env::temp_dir().join(unique);
            fs::create_dir_all(&path).expect("a temp dir");
            Self(path)
        }

        fn file(&self) -> PathBuf {
            self.0.join(DIR).join(FILE)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_written_pid_reads_back() {
        let temp = TempDir::new();
        let file = temp.file();
        write_at(&file, 4242).expect("the pid is written");
        assert_eq!(read_at(&file), Some(4242));
        let text = fs::read_to_string(&file).expect("the file is readable");
        assert!(
            text.ends_with('\n'),
            "the file ends with a newline, got {text:?}"
        );
    }

    #[test]
    fn a_missing_or_garbage_pid_file_is_no_pid() {
        let temp = TempDir::new();
        assert_eq!(read_at(&temp.file()), None, "a missing record is no pid");

        for text in [
            "",
            "   ",
            "not a pid",
            "12abc",
            "0",
            "0\n",
            "-1",
            "4294967296",
        ] {
            assert_eq!(parse(text), None, "{text:?} should not be a pid");
        }
        assert_eq!(
            parse(" 4242\n"),
            Some(4242),
            "surrounding whitespace is tolerated"
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_pid_that_is_not_a_sphere_is_not_live() {
        let ours = std::process::id();
        assert!(
            Path::new("/proc").join(ours.to_string()).exists(),
            "the test process exists"
        );
        assert!(
            !live(ours),
            "a live pid whose command line is not the overlay is not a sphere"
        );
        assert!(!live(0), "pid 0 is never a process");
        assert!(!live(u32::MAX), "a pid that does not exist is not live");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn the_overlay_is_recognised_by_its_executable_name() {
        assert!(
            is_overlay_cmdline(b"/usr/bin/vikram-companion-overlay\0--mode\0docked\0"),
            "the standalone overlay is a sphere"
        );
        assert!(
            !is_overlay_cmdline(
                b"/tmp/build/vikram-companion-overlay/out/vikram_companion_overlay-hash\0"
            ),
            "a path that merely names the crate is not the overlay binary"
        );
        assert!(
            is_overlay_cmdline(b"/usr/bin/vikram\0companion\0--with-tui\0"),
            "an in-process companion is a sphere: its pid is the one the record names"
        );
        assert!(
            is_overlay_cmdline(b"/usr/bin/vikram\0--model\0gpt-5\0companion\0"),
            "a global flag and its value before the subcommand still name the companion"
        );
        assert!(
            is_overlay_cmdline(b"/usr/bin/vikram\0--mode=plan\0companion\0--auto-hide\0"),
            "an inline flag value does not hide the subcommand"
        );
        assert!(
            !is_overlay_cmdline(b"/usr/bin/vikram\0chat\0companion\0"),
            "no argument named companion makes the CLI the overlay"
        );
        assert!(
            !is_overlay_cmdline(b"/usr/bin/vikram\0--model\0companion\0"),
            "a flag value that happens to be `companion` is not the subcommand"
        );
        assert!(
            !is_overlay_cmdline(b"/usr/bin/vikram\0\0"),
            "the bare CLI is the terminal, not a sphere"
        );
    }

    #[test]
    fn waiting_for_a_gone_pid_returns_at_once() {
        // Neither pid is a live sphere, so the grace wait must not spend its budget.
        let started = std::time::Instant::now();
        assert!(wait_until_gone(0));
        assert!(wait_until_gone(u32::MAX));
        assert!(
            started.elapsed() < REPLACED_GRACE,
            "a pid that is not live must not be waited on"
        );
    }

    #[test]
    fn clearing_a_missing_file_is_not_an_error() {
        let temp = TempDir::new();
        clear_at(&temp.file()).expect("clearing a record that was never there is not an error");
    }

    #[test]
    fn clearing_keeps_a_record_that_is_not_ours() {
        let temp = TempDir::new();
        let file = temp.file();
        write_at(&file, 4242).expect("the foreign pid is written");

        clear_if_ours(&file, 4243).expect("clearing someone else's record is not ours to do");
        assert_eq!(
            read_at(&file),
            Some(4242),
            "the other instance's record survives"
        );

        clear_if_ours(&file, 4242).expect("our own record is cleared");
        assert_eq!(read_at(&file), None);
    }
}
