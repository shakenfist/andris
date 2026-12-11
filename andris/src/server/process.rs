//! What the andris process itself costs: the CPU time it has used and
//! its resident memory, for the metrics lines.
//!
//! Both are read from `/proc`, as text, so this needs no `unsafe` and no
//! libc call. Only Linux has them; on other targets, and whenever the
//! text is not what is expected, they are `None`.

use std::time::Duration;

/// How many ticks of `utime` and `stime` make a second. `/proc/[pid]/stat`
/// counts in USER_HZ, which proc(5) documents and which is 100 on every
/// Linux target, whatever the kernel's own tick rate.
#[cfg(any(target_os = "linux", test))]
const USER_HZ: u64 = 100;

/// The CPU time this process has used since it started, user and system
/// together, or `None` if it cannot be read.
///
/// A cumulative total, which only grows: the CPU used over an interval
/// is the difference between two readings. Its resolution is one tick,
/// 10 ms.
#[cfg(target_os = "linux")]
pub fn cpu_time() -> Option<Duration> {
    use anyhow::Context;

    let stat = std::fs::read_to_string("/proc/self/stat")
        .context("reading /proc/self/stat for andris's CPU time")
        .ok()?;
    parse_stat_cpu_time(&stat)
}

/// The CPU time this process has used: not known on this target.
#[cfg(not(target_os = "linux"))]
pub fn cpu_time() -> Option<Duration> {
    None
}

/// The process's resident set, in bytes, as it is now. Unlike the peak
/// that `ru_maxrss` gives, it falls when memory is released.
#[cfg(target_os = "linux")]
pub fn resident_bytes() -> Option<u64> {
    use anyhow::Context;

    let status = std::fs::read_to_string("/proc/self/status")
        .context("reading /proc/self/status for andris's resident memory")
        .ok()?;
    parse_status_resident_bytes(&status)
}

/// The process's resident set, in bytes: not known on this target.
#[cfg(not(target_os = "linux"))]
pub fn resident_bytes() -> Option<u64> {
    None
}

/// `utime` plus `stime` from the text of `/proc/[pid]/stat`.
///
/// The second field, `comm`, is the executable's name in parentheses
/// and may itself hold spaces and parentheses, so the fields are
/// counted from after the last `)`: `state` is the first of them
/// (field 3), so `utime` and `stime` (fields 14 and 15) are the 12th
/// and 13th.
#[cfg(any(target_os = "linux", test))]
fn parse_stat_cpu_time(stat: &str) -> Option<Duration> {
    let after_comm = &stat[stat.rfind(')')? + 1..];
    let mut fields = after_comm.split_whitespace().skip(11);
    let utime: u64 = fields.next()?.parse().ok()?;
    let stime: u64 = fields.next()?.parse().ok()?;
    let ticks = utime.checked_add(stime)?;
    Some(Duration::new(
        ticks / USER_HZ,
        u32::try_from(ticks % USER_HZ * (1_000_000_000 / USER_HZ)).ok()?,
    ))
}

/// The `VmRSS` line of the text of `/proc/[pid]/status`, which is in
/// kilobytes (1024 bytes), as bytes.
#[cfg(any(target_os = "linux", test))]
fn parse_status_resident_bytes(status: &str) -> Option<u64> {
    let line = status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))?;
    let mut fields = line.split_whitespace();
    let kb: u64 = fields.next()?.parse().ok()?;
    (fields.next()? == "kB").then_some(())?;
    kb.checked_mul(1024)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// A `/proc/[pid]/stat` line with `comm` in place, `utime` 250 and
    /// `stime` 71.
    fn stat(comm: &str) -> String {
        format!(
            "4242 ({comm}) S 1 4242 4242 0 -1 4194560 100 0 0 0 250 71 0 0 20 0 3 0 5000 \
             1000000 300 18446744073709551615"
        )
    }

    #[test]
    fn cpu_time_is_utime_plus_stime_in_ticks() {
        assert_eq!(
            parse_stat_cpu_time(&stat("andris")),
            Some(Duration::from_millis(3210))
        );
    }

    #[test]
    fn a_comm_with_a_space_and_a_close_paren_does_not_shift_the_fields() {
        for comm in ["and ris", "a) b", "(x) S 9 9 (", "ab)"] {
            assert_eq!(
                parse_stat_cpu_time(&stat(comm)),
                Some(Duration::from_millis(3210)),
                "{comm}"
            );
        }
    }

    #[test]
    fn a_stat_line_that_is_short_or_not_numbers_is_none() {
        assert_eq!(parse_stat_cpu_time("4242 (andris) S 1 2 3"), None);
        assert_eq!(parse_stat_cpu_time("no parens at all"), None);
        assert_eq!(
            parse_stat_cpu_time(&stat("andris").replace("250 71", "many 71")),
            None
        );
    }

    #[test]
    fn resident_bytes_are_vmrss_in_kilobytes() {
        let status = "Name:\tandris\nVmPeak:\t  9000 kB\nVmRSS:\t    6616 kB\nThreads:\t3\n";
        assert_eq!(parse_status_resident_bytes(status), Some(6616 * 1024));
        assert_eq!(parse_status_resident_bytes("Name:\tandris\n"), None);
        assert_eq!(parse_status_resident_bytes("VmRSS:\t12 MB\n"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cpu_time_only_grows() {
        let before = cpu_time().unwrap();
        // Burn a little CPU so the second reading is not the same
        // tick; it need only never be less.
        let mut x = 0u64;
        for i in 0..5_000_000u64 {
            x = x.wrapping_add(std::hint::black_box(i));
        }
        std::hint::black_box(x);
        assert!(cpu_time().unwrap() >= before);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn this_process_has_resident_memory() {
        let bytes = resident_bytes().unwrap();
        assert!(bytes > 100_000, "{bytes}");
    }
}
