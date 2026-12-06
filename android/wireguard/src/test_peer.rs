use std::time::Duration;

#[cfg(not(all(target_os = "android", feature = "test-peer")))]
type Clock = std::time::Instant;
#[cfg(not(all(target_os = "android", feature = "test-peer")))]
fn now() -> Option<Clock> {
    Some(Clock::now())
}

// Count suspend time on Android so a resumed device cannot serve expired peers.
#[cfg(all(target_os = "android", feature = "test-peer"))]
type Clock = Duration;
#[cfg(all(target_os = "android", feature = "test-peer"))]
fn now() -> Option<Clock> {
    let mut timespec = std::mem::MaybeUninit::<libc::timespec>::uninit();
    if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, timespec.as_mut_ptr()) } != 0 {
        return None;
    }
    let timespec = unsafe { timespec.assume_init() };
    Some(Duration::new(
        timespec.tv_sec as u64,
        timespec.tv_nsec as u32,
    ))
}

pub struct TestPeer {
    pub suffix: u8,
    deadline: Clock,
}

impl TestPeer {
    pub fn new(suffix: u8, ttl: Duration) -> Option<Self> {
        if ttl.is_zero() || ttl > Duration::from_secs(7200) {
            return None;
        }
        Some(Self {
            suffix,
            deadline: now()?.checked_add(ttl)?,
        })
    }

    pub fn expired(&self) -> bool {
        now().is_none_or(|now| now >= self.deadline)
    }
}
