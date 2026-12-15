//! Small display formatters shared by the transcript, composer and sidebar.

use std::time::{SystemTime, UNIX_EPOCH};

/// Compact token counts: `1.2k`, `34.5k`, `1.00M`.
pub fn tokens(count: u64) -> String {
    if count < 1_000 {
        return count.to_string();
    }
    if count < 1_000_000 {
        let value = format!("{:.1}k", count as f64 / 1_000.);
        return value.replace(".0k", "k");
    }
    format!("{:.2}M", count as f64 / 1_000_000.)
}

/// A turn's wall-clock time: one decimal below a minute (`16.9s`), then
/// minutes and zero-padded seconds (`1m 07s`). Rounding happens before the
/// minute split, so `59.95s` reads `1m 00s`, never `60.0s`.
pub fn duration(ms: u64) -> String {
    let tenths = (ms + 50) / 100;
    if tenths < 600 {
        format!("{}.{}s", tenths / 10, tenths % 10)
    } else {
        format!("{}m {:02}s", tenths / 600, (tenths % 600) / 10)
    }
}

/// A message timestamp as `04:02 PM`, in the local time zone.
pub fn clock_time(timestamp_ms: i64) -> String {
    let seconds = timestamp_ms.div_euclid(1_000) as libc::time_t;
    let mut broken_down = unsafe { std::mem::zeroed::<libc::tm>() };
    // SAFETY: `localtime_r` writes into the provided `tm`, and both pointers
    // are valid for the call.
    unsafe {
        libc::localtime_r(&seconds, &mut broken_down);
    }
    clock_parts(broken_down.tm_hour, broken_down.tm_min)
}

fn clock_parts(hour: i32, minute: i32) -> String {
    let suffix = if hour < 12 { "AM" } else { "PM" };
    let hour = match hour % 12 {
        0 => 12,
        hour => hour,
    };
    format!("{hour:02}:{minute:02} {suffix}")
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_counts_are_compact() {
        assert_eq!(tokens(0), "0");
        assert_eq!(tokens(999), "999");
        assert_eq!(tokens(1_200), "1.2k");
        assert_eq!(tokens(2_000), "2k");
        assert_eq!(tokens(94_800), "94.8k");
        assert_eq!(tokens(1_000_000), "1.00M");
        assert_eq!(tokens(1_234_567), "1.23M");
    }

    #[test]
    fn durations_are_decimal_then_minutes() {
        assert_eq!(duration(0), "0.0s");
        assert_eq!(duration(400), "0.4s");
        assert_eq!(duration(16_900), "16.9s");
        assert_eq!(duration(59_949), "59.9s");
        assert_eq!(duration(59_950), "1m 00s");
        assert_eq!(duration(67_000), "1m 07s");
        assert_eq!(duration(3_600_000), "60m 00s");
    }

    #[test]
    fn clock_time_formats_a_real_timestamp() {
        let formatted = clock_time(1_764_000_000_000);
        assert!(formatted.ends_with("AM") || formatted.ends_with("PM"));
        assert_eq!(formatted.len(), 8);
    }

    #[test]
    fn clock_is_twelve_hour_with_a_suffix() {
        assert_eq!(clock_parts(16, 2), "04:02 PM");
        assert_eq!(clock_parts(0, 5), "12:05 AM");
        assert_eq!(clock_parts(12, 0), "12:00 PM");
        assert_eq!(clock_parts(9, 30), "09:30 AM");
    }
}
