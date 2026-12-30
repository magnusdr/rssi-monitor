use std::sync::OnceLock;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

fn origin() -> Instant {
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    *ORIGIN.get_or_init(Instant::now)
}

/// Process-wide monotonic microseconds. Safe to compare across threads.
pub fn mono_us() -> u64 {
    origin().elapsed().as_micros() as u64
}

pub fn utc_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Duration of one persisted rollup / timeline bucket.
pub const ROLLUP_BUCKET_MS: i64 = 10_000;

pub fn rollup_start_ms(ts_utc_ms: i64) -> i64 {
    ts_utc_ms - ts_utc_ms.rem_euclid(ROLLUP_BUCKET_MS)
}

pub fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(s, "{b:02x}");
    }
    s
}

pub fn set_thread_priority_below_normal() {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
        };
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}
