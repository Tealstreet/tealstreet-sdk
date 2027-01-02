//! Time since the machine started, on a clock that nobody sets and that goes on while the
//! machine is suspended. `std` and `tokio` instants stop during a suspend on Linux, so a lease
//! counted on them would still look valid after one.
use std::time::Duration;

#[cfg(target_os = "linux")]
const CLOCK: libc::clockid_t = libc::CLOCK_BOOTTIME;
// On macOS this one goes on during a suspend.
#[cfg(not(target_os = "linux"))]
const CLOCK: libc::clockid_t = libc::CLOCK_MONOTONIC;

pub fn now() -> Duration {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `time` is a valid, writable timespec for the whole call.
    let result = unsafe { libc::clock_gettime(CLOCK, &mut time) };
    assert_eq!(result, 0, "the steady clock is readable");
    Duration::new(
        u64::try_from(time.tv_sec).expect("time since start"),
        u32::try_from(time.tv_nsec).expect("nanoseconds"),
    )
}
