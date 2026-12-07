//! Time conversion utilities for FUSE operations.

use std::convert::TryFrom;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

/// Converts a `SystemTime` to a tuple of (seconds, nanoseconds) since the Unix epoch.
///
/// This handles times before the Unix epoch by returning negative seconds.
/// Values that overflow `i64` are saturated to `i64::MAX` or `i64::MIN`.
pub(crate) fn time_from_system_time(system_time: &SystemTime) -> (i64, u32) {
    // Convert to signed 64-bit time with epoch at 0
    match system_time.duration_since(UNIX_EPOCH) {
        Ok(duration) => match i64::try_from(duration.as_secs()) {
            Ok(secs) => (secs, duration.subsec_nanos()),
            Err(_) => (i64::MAX, 999_999_999),
        },
        Err(before_epoch_error) => {
            let d = before_epoch_error.duration();
            let secs = d.as_secs();
            let nanos = d.subsec_nanos();

            // Minus min representable value.
            if (secs, nanos) >= (i64::MAX as u64 + 1, 0) {
                // Saturate.
                (i64::MIN, 0)
            } else if nanos == 0 {
                (-(secs as i64), 0)
            } else {
                (-(secs as i64) - 1, 1_000_000_000 - nanos)
            }
        }
    }
}

/// Converts a tuple of (seconds, nanoseconds) since the Unix epoch to a `SystemTime`.
///
/// This handles negative seconds (times before the Unix epoch) using Euclidean POSIX
/// `timespec` semantics (`secs + nsecs * 1e-9`) and saturates safely without panicking
/// for any `(i64, u32)` input including `i64::MIN`.
pub(crate) fn system_time_from_time(secs: i64, nsecs: u32) -> SystemTime {
    let extra_secs = (nsecs / 1_000_000_000) as u64;
    let rem_nsecs = nsecs % 1_000_000_000;
    if secs >= 0 {
        let total_secs = (secs as u64).saturating_add(extra_secs);
        let d = Duration::new(total_secs, rem_nsecs);
        SystemTime::UNIX_EPOCH.checked_add(d).unwrap_or_else(|| {
            SystemTime::UNIX_EPOCH
                .checked_add(Duration::new(i64::MAX as u64, 999_999_999))
                .unwrap_or(SystemTime::UNIX_EPOCH)
        })
    } else {
        let neg_secs = secs.unsigned_abs();
        if extra_secs >= neg_secs {
            let d = Duration::new(extra_secs - neg_secs, rem_nsecs);
            return SystemTime::UNIX_EPOCH.checked_add(d).unwrap_or(SystemTime::UNIX_EPOCH);
        }
        let mut sub_secs = neg_secs - extra_secs;
        let sub_nsecs = if rem_nsecs == 0 {
            0
        } else {
            sub_secs -= 1;
            1_000_000_000 - rem_nsecs
        };
        let d = Duration::new(sub_secs, sub_nsecs);
        SystemTime::UNIX_EPOCH.checked_sub(d).unwrap_or_else(|| {
            SystemTime::UNIX_EPOCH
                .checked_sub(Duration::new(i64::MAX as u64, 999_999_999))
                .unwrap_or(SystemTime::UNIX_EPOCH)
        })
    }
}

#[cfg(test)]
mod test {
    use std::time::Duration;
    use std::time::UNIX_EPOCH;

    use crate::time::system_time_from_time;
    use crate::time::time_from_system_time;

    #[test]
    fn test_time_from_system_time_negative() {
        let before_epoch = UNIX_EPOCH - Duration::new(1, 200_000_000);
        let (secs, nanos) = time_from_system_time(&before_epoch);
        assert_eq!((-2, 800_000_000), (secs, nanos));
        assert_eq!(system_time_from_time(secs, nanos), before_epoch);
    }

    #[test]
    fn test_system_time_from_time_pre_1970_and_extremes() {
        // -2s + 0.8s = -1.2s (NOT -2.8s)
        let t = system_time_from_time(-2, 800_000_000);
        assert_eq!(t, UNIX_EPOCH - Duration::new(1, 200_000_000));
        assert_eq!(time_from_system_time(&t), (-2, 800_000_000));

        // -1s + 0.5s = -0.5s
        let t = system_time_from_time(-1, 500_000_000);
        assert_eq!(t, UNIX_EPOCH - Duration::new(0, 500_000_000));
        assert_eq!(time_from_system_time(&t), (-1, 500_000_000));

        // 1904-01-01 (macOS HFS epoch)
        let t = system_time_from_time(-2_082_844_800, 0);
        assert_eq!(t, UNIX_EPOCH - Duration::new(2_082_844_800, 0));
        assert_eq!(time_from_system_time(&t), (-2_082_844_800, 0));

        // i64::MIN must never panic
        let t_min = system_time_from_time(i64::MIN, 0);
        assert_eq!(time_from_system_time(&t_min), (i64::MIN, 0));
        let t_min_ns = system_time_from_time(i64::MIN, 200_000_000);
        assert_eq!(time_from_system_time(&t_min_ns), (i64::MIN, 200_000_000));

        // Overflowing positive/negative nanoseconds must never panic
        let _ = system_time_from_time(i64::MAX, u32::MAX);
        let _ = system_time_from_time(i64::MIN, u32::MAX);
        assert_eq!(
            system_time_from_time(-2, 2_500_000_000),
            UNIX_EPOCH + Duration::new(0, 500_000_000)
        );
    }

    #[test]
    fn test_time_from_system_time_i64_min_boundary() {
        // timespec { tv_sec: i64::MIN, tv_nsec: 0 }
        let min_system_time = UNIX_EPOCH - Duration::new(i64::MAX as u64 + 1, 0);
        let (secs, nanos) = time_from_system_time(&min_system_time);
        assert_eq!((i64::MIN, 0), (secs, nanos));

        let min_system_time_plus_eps = UNIX_EPOCH - Duration::new(i64::MAX as u64, 800_000_000);
        let (secs, nanos) = time_from_system_time(&min_system_time_plus_eps);
        assert_eq!((i64::MIN, 200_000_000), (secs, nanos));

        let min_system_time_plus_one = UNIX_EPOCH - Duration::new(i64::MAX as u64, 0);
        let (secs, nanos) = time_from_system_time(&min_system_time_plus_one);
        assert_eq!((i64::MIN + 1, 0), (secs, nanos));
    }
}
