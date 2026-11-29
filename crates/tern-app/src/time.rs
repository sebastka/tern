//! Dates and times, in the user's local time zone (jiff).
//!
//! The time zone comes from `TZ` or `/etc/localtime`, its rules from `TZDIR`
//! or the system's zoneinfo directory. Without them, UTC is used.

use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::{Timestamp, ZonedDateTime};

/// Unix seconds, now.
pub fn now_unix() -> i64 {
    Timestamp::now().as_second()
}

/// Unix seconds in local time (dates out of range count as the epoch).
pub fn local(unix: i64) -> ZonedDateTime {
    Timestamp::from_second(unix).unwrap_or(Timestamp::UNIX_EPOCH).to_zoned_datetime(TimeZone::system())
}

/// Today's date, local time.
pub fn today() -> Date {
    ZonedDateTime::now().date()
}

/// The `Date:` header for a message sent now (RFC 2822, local offset).
pub fn rfc2822_now() -> String {
    jiff::fmt::rfc2822::to_string(&ZonedDateTime::now()).unwrap_or_default()
}

/// Short local date and time for quote headers: "Wed, 07 Oct 2026 14:05".
pub fn short_local(unix: i64) -> String {
    local(unix).strftime("%a, %d %b %Y %H:%M").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc2822_parses_back() {
        let header = rfc2822_now();
        let parsed = jiff::fmt::rfc2822::parse(&header).expect(&header);
        assert!((parsed.timestamp().as_second() - now_unix()).abs() < 5, "{header}");
    }

    #[test]
    fn short_and_local_agree() {
        // 2026-10-07 12:00 UTC is the same day everywhere but Kiribati & co.
        let ts = 1_791_374_400;
        let z = local(ts);
        assert_eq!(short_local(ts), z.strftime("%a, %d %b %Y %H:%M").to_string());
        assert_eq!(z.timestamp().as_second(), ts);
        // Out of jiff's range: the epoch, no panic.
        assert_eq!(local(i64::MAX).timestamp(), Timestamp::UNIX_EPOCH);
    }
}
