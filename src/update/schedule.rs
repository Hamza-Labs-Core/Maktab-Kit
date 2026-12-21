// SPDX-License-Identifier: MPL-2.0
//! Background update-check scheduler, retry backoff, and sleep-aware clocks,
//! ported from Bareed's `src/update.rs`.

use std::time::Duration;

/// Background check cadence: every 4 hours, with up to 15 minutes of jitter.
pub const RECHECK_INTERVAL: Duration = Duration::from_secs(4 * 60 * 60);
/// Jitter applied to [`RECHECK_INTERVAL`] so clients spread their requests.
pub const RECHECK_JITTER: Duration = Duration::from_secs(15 * 60);
/// Minimum spacing between non-retry background checks.
pub const RECHECK_FLOOR: Duration = Duration::from_secs(30 * 60);
/// Polling tick used to detect due checks (and wake-from-sleep) on Unix.
pub const RECHECK_TICK: Duration = Duration::from_secs(60);
/// Initial retry delay when offline (doubles up to [`RETRY_LONGEST`]).
pub const RETRY_FIRST: Duration = Duration::from_secs(60);
/// Maximum retry delay when offline or resuming a stalled download.
pub const RETRY_LONGEST: Duration = Duration::from_secs(30 * 60);

/// How a check or download attempt ended, which governs the next schedule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferCause {
    /// Settled answer or fatal failure that retrying immediately won't change.
    Settled,
    /// Server could not be reached. Cheap to retry with exponential backoff.
    Offline,
    /// Download interrupted mid-transfer. Partial bytes are kept to resume.
    Stalled,
    /// Unasked background download reached its metered data share.
    Paused,
}

/// UI / app state queried before launching a background update check.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Gate {
    /// Whether the app is running from an updatable installation.
    pub installed: bool,
    /// Whether a verified update is already staged and awaiting restart.
    pub staged: bool,
    /// Whether an update check or install is already in progress.
    pub busy: bool,
    /// Whether a previous attempt requires user attention before retrying.
    pub blocked: bool,
}

/// Why a background check was skipped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Skip {
    /// Not running from an installed copy.
    NotInstalled,
    /// An update is already staged.
    Staged,
    /// A check is already running.
    Busy,
    /// Waiting on user action after a previous block/failure.
    Blocked,
    /// Less than [`RECHECK_FLOOR`] has elapsed since the previous check.
    TooSoon,
}

/// Stateful scheduler deciding when the next background check is due.
#[derive(Clone, Debug, Default)]
pub struct Recheck {
    last: Option<Duration>,
    next: Option<Duration>,
    retry: bool,
    failures: u32,
    seen: Option<(Duration, Duration)>,
}

impl Recheck {
    /// Creates a new idle scheduler.
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of consecutive offline failures recorded.
    pub fn consecutive_failures(&self) -> u32 {
        self.failures
    }

    /// Planned timestamp on the sleep-inclusive clock for the next check.
    pub fn next_check(&self) -> Option<Duration> {
        self.next
    }

    /// Returns `true` when the next background check is due at `(now, awake)`.
    /// After the machine slept, any pending retry runs immediately with reset
    /// backoff.
    pub fn due(&mut self, now: Duration, awake: Duration) -> bool {
        let woke = self.seen.is_some_and(|(then, was)| {
            now.saturating_sub(then)
                .saturating_sub(awake.saturating_sub(was))
                > RECHECK_TICK * 2
        });
        self.seen = Some((now, awake));
        if woke && self.retry {
            self.failures = 0;
            self.next = Some(now);
        }
        self.next.is_some_and(|next| now >= next)
    }

    /// Schedules the next check after an attempt ended with `cause`.
    pub fn plan(&mut self, now: Duration, cause: TransferCause, sample: u64) {
        self.retry = matches!(cause, TransferCause::Offline | TransferCause::Stalled);
        self.failures = if cause == TransferCause::Offline {
            self.failures.saturating_add(1)
        } else {
            0
        };
        self.next = Some(
            now + match cause {
                TransferCause::Offline => spread(retry_delay(self.failures), sample),
                TransferCause::Stalled => spread(RETRY_LONGEST, sample),
                TransferCause::Settled | TransferCause::Paused => recheck_delay(sample),
            },
        );
    }

    /// Checks whether a background check may start at `now` under `gate`.
    pub fn allow_background(&mut self, now: Duration, gate: Gate) -> Result<(), Skip> {
        if !gate.installed {
            return Err(Skip::NotInstalled);
        }
        if gate.staged {
            return Err(Skip::Staged);
        }
        if gate.busy {
            return Err(Skip::Busy);
        }
        if gate.blocked {
            return Err(Skip::Blocked);
        }
        if !self.retry
            && self
                .last
                .is_some_and(|last| now.saturating_sub(last) < RECHECK_FLOOR)
        {
            return Err(Skip::TooSoon);
        }
        self.last = Some(now);
        Ok(())
    }

    /// Records that the user triggered a manual check at `now`.
    pub fn record_manual(&mut self, now: Duration) {
        self.last = Some(now);
    }
}

/// Computes the 4h ± 15m wait before the next normal background check.
pub fn recheck_delay(sample: u64) -> Duration {
    let span = RECHECK_JITTER.as_secs() * 2 + 1;
    RECHECK_INTERVAL - RECHECK_JITTER + Duration::from_secs(sample % span)
}

/// Spreads a retry wait by up to +25% to avoid thundering herds.
pub fn spread(wait: Duration, sample: u64) -> Duration {
    wait + Duration::from_millis(sample % (wait.as_millis() as u64 / 4 + 1))
}

/// Exponential backoff delay (1, 2, 4, 8, 16, 30 min) after `failures` offline checks.
pub fn retry_delay(failures: u32) -> Duration {
    RETRY_FIRST
        .saturating_mul(1 << failures.saturating_sub(1).min(5))
        .min(RETRY_LONGEST)
}

/// Monotonic time including system sleep.
pub fn clock() -> Duration {
    #[cfg(windows)]
    {
        static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        START.get_or_init(std::time::Instant::now).elapsed()
    }
    #[cfg(unix)]
    {
        #[cfg(target_os = "linux")]
        const CLOCK: libc::clockid_t = libc::CLOCK_BOOTTIME;
        #[cfg(not(target_os = "linux"))]
        const CLOCK: libc::clockid_t = libc::CLOCK_MONOTONIC;
        let mut time = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `time` is a valid stack `timespec` out-parameter.
        unsafe { libc::clock_gettime(CLOCK, &mut time) };
        Duration::new(time.tv_sec.max(0) as u64, time.tv_nsec.max(0) as u32)
    }
}

/// Monotonic time excluding system sleep.
pub fn awake() -> Duration {
    #[cfg(windows)]
    {
        let mut time = 0u64;
        // SAFETY: `time` is a valid out-parameter for Windows interrupt time.
        unsafe {
            windows_sys::Win32::System::WindowsProgramming::QueryUnbiasedInterruptTime(&mut time);
        }
        Duration::from_nanos(time.saturating_mul(100))
    }
    #[cfg(unix)]
    {
        #[cfg(target_os = "linux")]
        const CLOCK: libc::clockid_t = libc::CLOCK_MONOTONIC;
        #[cfg(not(target_os = "linux"))]
        const CLOCK: libc::clockid_t = libc::CLOCK_UPTIME_RAW;
        let mut time = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `time` is a valid stack `timespec` out-parameter.
        unsafe { libc::clock_gettime(CLOCK, &mut time) };
        Duration::new(time.tv_sec.max(0) as u64, time.tv_nsec.max(0) as u32)
    }
}

/// Returns a random 64-bit jitter sample.
pub fn random_sample() -> u64 {
    let mut sample = [0u8; 8];
    let _ = getrandom::fill(&mut sample);
    u64::from_le_bytes(sample)
}
