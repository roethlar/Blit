//! Canonical filesystem-metadata conversion for wire and presentation fields.
//!
//! TRANSFER_RULINGS T1: a file's time is compared, and carried on the wire,
//! as SIGNED whole seconds since 1970 by the one conversion here,
//! [`unix_seconds`] — the second the time falls in, before 1970 as after.
//! A time that cannot be read is [`None`], never a number: zero is 1970
//! itself, a real time a file can have, and taken for "could not be read"
//! it called a file of that second the same as one whose time was unknown.

use std::fs::Metadata;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The second `time` falls in, as signed whole seconds since 1970: the
/// floor, before 1970 as after. Half a second before 1970 is −1 — it was
/// 0 here, the value of 1970 itself.
pub fn unix_seconds(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(after) => i64::try_from(after.as_secs()).unwrap_or(i64::MAX),
        Err(before) => {
            let before = before.duration();
            let whole = i64::try_from(before.as_secs()).unwrap_or(i64::MAX);
            // A time a fraction of a second before a whole second lies in
            // the second before that one.
            if before.subsec_nanos() == 0 {
                -whole
            } else {
                (-whole).saturating_sub(1)
            }
        }
    }
}

/// The start of the second `seconds` names — [`unix_seconds`] read back,
/// before 1970 as after.
pub fn system_time_of(seconds: i64) -> SystemTime {
    if seconds >= 0 {
        UNIX_EPOCH + Duration::from_secs(seconds.unsigned_abs())
    } else {
        UNIX_EPOCH - Duration::from_secs(seconds.unsigned_abs())
    }
}

/// A file's modification time as [`unix_seconds`]; `None` when it cannot
/// be read — which is no time at all, and never 1970.
pub fn mtime_seconds(metadata: &Metadata) -> Option<i64> {
    metadata.modified().ok().map(unix_seconds)
}

/// [`mtime_seconds`] of the file at `path`, of whose look `metadata` is:
/// how a comparison reads a destination's time (and both of `check`'s).
/// cr-r50-4: in this crate's tests a path can be made one whose time cannot
/// be read ([`time_unreadable_at`]) — no filesystem this suite runs on has
/// such a file. (A source scan reads its times through a seam of its own,
/// `remote::transfer::source::time_unreadable_at`.)
pub(crate) fn mtime_seconds_at(path: &std::path::Path, metadata: &Metadata) -> Option<i64> {
    #[cfg(test)]
    if time_unread_in_tests(path) {
        return None;
    }
    let _ = path;
    mtime_seconds(metadata)
}

#[cfg(test)]
static TIME_UNREADABLE_IN_TESTS: std::sync::Mutex<Vec<std::path::PathBuf>> =
    std::sync::Mutex::new(Vec::new());

/// Whether a test made `path` one whose time cannot be read.
#[cfg(test)]
pub(crate) fn time_unread_in_tests(path: &std::path::Path) -> bool {
    TIME_UNREADABLE_IN_TESTS
        .lock()
        .is_ok_and(|paths| paths.iter().any(|unread| unread == path))
}

/// Test seam: while the guard lives, a look at `path` through
/// [`mtime_seconds_at`] reads no time.
#[cfg(test)]
pub(crate) fn time_unreadable_at(path: std::path::PathBuf) -> impl Drop {
    struct Readable(std::path::PathBuf);
    impl Drop for Readable {
        fn drop(&mut self) {
            if let Ok(mut paths) = TIME_UNREADABLE_IN_TESTS.lock() {
                paths.retain(|unread| unread != &self.0);
            }
        }
    }
    TIME_UNREADABLE_IN_TESTS
        .lock()
        .expect("time-unreadable paths")
        .push(path.clone());
    Readable(path)
}

/// Return the Unix permission mode carried by transfer headers.
///
/// Non-Unix peers carry zero; Windows attributes use the separate Windows
/// metadata contract.
pub fn permissions_mode(metadata: &Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode()
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::Duration;

    #[test]
    fn signed_unix_seconds_preserve_both_epoch_sides() {
        let after = UNIX_EPOCH + Duration::from_secs(17);
        let before = UNIX_EPOCH - Duration::from_secs(9);
        assert_eq!(unix_seconds(after), 17);
        assert_eq!(unix_seconds(before), -9);
    }

    /// TRANSFER_RULINGS T1: the second a time falls in, before 1970 as
    /// after — never 0 for a time that is not in 1970's first second.
    #[test]
    fn a_time_is_the_second_it_falls_in_on_both_sides_of_1970() {
        let at = |nanos: i128| {
            if nanos >= 0 {
                UNIX_EPOCH + Duration::from_nanos(nanos as u64)
            } else {
                UNIX_EPOCH - Duration::from_nanos(nanos.unsigned_abs() as u64)
            }
        };
        const S: i128 = 1_000_000_000;
        for (nanos, second) in [
            (0, 0),
            (1, 0),
            (S - 1, 0),
            (S, 1),
            (S + S / 2, 1),
            (-1, -1),
            (-S / 2, -1),
            (-S, -1),
            (-S - 1, -2),
            (-S - S / 2, -2),
            (-2 * S, -2),
            (-365 * 86_400 * S, -31_536_000),
            (1_700_000_000 * S + 999_999_999, 1_700_000_000),
        ] {
            assert_eq!(unix_seconds(at(nanos)), second, "{nanos} ns");
        }
    }

    /// Read back, a whole second is itself, on both sides of 1970.
    #[test]
    fn a_whole_second_reads_back_as_itself() {
        for second in [-31_536_000, -2, -1, 0, 1, 1_700_000_000] {
            assert_eq!(unix_seconds(system_time_of(second)), second);
        }
    }

    #[test]
    fn metadata_mtime_is_available_for_a_regular_file() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("file");
        fs::write(&path, b"x").expect("write fixture");
        assert!(mtime_seconds(&fs::metadata(path).expect("metadata")).is_some());
    }

    #[cfg(unix)]
    #[test]
    fn permissions_preserve_unix_mode_bits() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("file");
        fs::write(&path, b"x").expect("write fixture");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).expect("set permissions");
        assert_eq!(
            permissions_mode(&fs::metadata(path).expect("metadata")) & 0o777,
            0o640
        );
    }

    #[cfg(not(unix))]
    #[test]
    fn permissions_are_zero_off_unix() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("file");
        fs::write(&path, b"x").expect("write fixture");
        assert_eq!(permissions_mode(&fs::metadata(path).expect("metadata")), 0);
    }
}
