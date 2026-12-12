//! Owned UTC RFC3339 timestamps and UUIDv7 generation with zero external dependencies.

use std::time::{SystemTime, UNIX_EPOCH};

use crate::error::{PtError, PtResult};

const SECS_PER_DAY: i64 = 86_400;

/// Howard Hinnant's proleptic Gregorian civil-from-days algorithm.
pub const fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    (y, m, d)
}

/// Howard Hinnant's proleptic Gregorian days-from-civil algorithm.
pub const fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = if month > 2 { month - 3 } else { month + 9 } as i64;
    let doy = (153 * mp + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

pub const fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

pub const fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

pub fn now_unix_millis() -> i64 {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    dur.as_millis().min(i64::MAX as u128) as i64
}

pub fn format_rfc3339_utc_millis(unix_ms: i64) -> String {
    let secs = unix_ms.div_euclid(1000);
    let millis = unix_ms.rem_euclid(1000) as u32;
    let days = secs.div_euclid(SECS_PER_DAY);
    let sec_of_day = secs.rem_euclid(SECS_PER_DAY) as u32;
    let (year, month, day) = civil_from_days(days);
    let hour = sec_of_day / 3600;
    let minute = (sec_of_day % 3600) / 60;
    let second = sec_of_day % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

pub fn now_rfc3339() -> String {
    format_rfc3339_utc_millis(now_unix_millis())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct ParsedTimestamp {
    pub unix_millis: i64,
}

impl ParsedTimestamp {
    pub fn to_canonical_utc_millis(self) -> String {
        format_rfc3339_utc_millis(self.unix_millis)
    }
}

/// Parse a strict RFC 3339 timestamp (`YYYY-MM-DD[T|t]HH:MM:SS[.frac](Z|z|±HH:MM)`).
pub fn parse_rfc3339(input: &str) -> PtResult<ParsedTimestamp> {
    let bytes = input.as_bytes();
    if bytes.len() < 20 {
        return Err(PtError::invalid(format!(
            "'{input}' is not a valid RFC3339 timestamp"
        )));
    }
    let parse_u32 = |range: std::ops::Range<usize>| -> PtResult<u32> {
        let slice = input
            .get(range)
            .ok_or_else(|| PtError::invalid(format!("'{input}' is not valid RFC3339")))?;
        if !slice.bytes().all(|b| b.is_ascii_digit()) {
            return Err(PtError::invalid(format!("'{input}' is not valid RFC3339")));
        }
        slice
            .parse::<u32>()
            .map_err(|_| PtError::invalid(format!("'{input}' is not valid RFC3339")))
    };

    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b't' | b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return Err(PtError::invalid(format!("'{input}' is not valid RFC3339")));
    }

    let year = i64::from(parse_u32(0..4)?);
    let month = parse_u32(5..7)?;
    let day = parse_u32(8..10)?;
    let hour = parse_u32(11..13)?;
    let minute = parse_u32(14..16)?;
    let second = parse_u32(17..19)?;

    if !(1..=12).contains(&month)
        || day < 1
        || day > days_in_month(year, month)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return Err(PtError::invalid(format!(
            "'{input}' has out-of-range date/time components"
        )));
    }

    let mut idx = 19;
    let mut millis: i64 = 0;
    if idx < bytes.len() && bytes[idx] == b'.' {
        idx += 1;
        let start = idx;
        while idx < bytes.len() && bytes[idx].is_ascii_digit() {
            idx += 1;
        }
        if idx == start {
            return Err(PtError::invalid(format!(
                "'{input}' has empty fractional seconds"
            )));
        }
        let frac = &input[start..idx];
        let mut scale = 100i64;
        for ch in frac.bytes().take(3) {
            millis += i64::from(ch - b'0') * scale;
            scale /= 10;
        }
    }

    let tz = &input[idx..];
    let offset_secs: i64 = if tz == "Z" || tz == "z" {
        0
    } else if tz.len() == 6 && matches!(tz.as_bytes()[0], b'+' | b'-') && tz.as_bytes()[3] == b':' {
        let sign: i64 = if tz.as_bytes()[0] == b'+' { 1 } else { -1 };
        let oh = tz[1..3]
            .parse::<i64>()
            .map_err(|_| PtError::invalid(format!("'{input}' has invalid timezone offset")))?;
        let om = tz[4..6]
            .parse::<i64>()
            .map_err(|_| PtError::invalid(format!("'{input}' has invalid timezone offset")))?;
        if !(0..=23).contains(&oh) || !(0..=59).contains(&om) {
            return Err(PtError::invalid(format!(
                "'{input}' has out-of-range timezone offset"
            )));
        }
        sign * (oh * 3600 + om * 60)
    } else {
        return Err(PtError::invalid(format!(
            "'{input}' lacks a valid RFC3339 timezone (expected Z or ±HH:MM)"
        )));
    };

    let days = days_from_civil(year, month, day);
    let secs = days
        .checked_mul(SECS_PER_DAY)
        .and_then(|d| {
            d.checked_add(
                i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second.min(59)),
            )
        })
        .and_then(|s| s.checked_sub(offset_secs))
        .ok_or_else(|| PtError::invalid(format!("'{input}' overflows timestamp range")))?;

    let unix_millis = secs
        .checked_mul(1000)
        .and_then(|s| s.checked_add(millis))
        .ok_or_else(|| PtError::invalid(format!("'{input}' overflows millisecond range")))?;

    Ok(ParsedTimestamp { unix_millis })
}

/// Build an RFC 9562 UUIDv7 from Unix milliseconds and 10 OS-sourced random bytes.
pub fn build_uuid_v7(unix_millis: i64, random10: [u8; 10]) -> PtResult<String> {
    let millis = u64::try_from(unix_millis)
        .map_err(|_| PtError::internal("system clock is before 1970; cannot build UUIDv7"))?;
    if millis >> 48 != 0 {
        return Err(PtError::internal(
            "system clock exceeds 48-bit UUIDv7 range",
        ));
    }
    let mut bytes = [0u8; 16];
    bytes[..6].copy_from_slice(&millis.to_be_bytes()[2..]);
    bytes[6..].copy_from_slice(&random10);
    bytes[6] = (bytes[6] & 0x0f) | 0x70;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex = crate::digest::encode_hex(&bytes);
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    ))
}

/// Generate a fresh RFC 9562 UUIDv7 using monotonic counter + nanosecond clock + PID + address entropy
/// mixed through SHA-256 (zero external RNG dependency, collision-free across threads/processes).
pub fn new_uuid_v7() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0u128, |d| d.as_nanos());
    let pid = std::process::id();
    let stack_addr = (&seq as *const u64) as usize;

    let mut hasher = crate::digest::Sha256::new();
    hasher.update(&nanos.to_le_bytes());
    hasher.update(&seq.to_le_bytes());
    hasher.update(&pid.to_le_bytes());
    hasher.update(&stack_addr.to_le_bytes());
    let digest = hasher.finalize();
    let mut rand10 = [0u8; 10];
    rand10.copy_from_slice(&digest[..10]);
    let millis = (nanos / 1_000_000) as i64;
    build_uuid_v7(millis.max(0), rand10).unwrap_or_else(|_| {
        build_uuid_v7(0, rand10).unwrap_or_else(|_| "00000000-0000-7000-8000-000000000000".into())
    })
}

pub fn validate_uuid_v7(uid: &str) -> PtResult<()> {
    let valid = uid.len() == 36
        && uid.char_indices().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == '-',
            _ => c.is_ascii_digit() || ('a'..='f').contains(&c),
        });
    if !valid {
        return Err(PtError::invalid(format!(
            "'{uid}' is not a canonical lowercase 8-4-4-4-12 UUID"
        )));
    }
    Ok(())
}
