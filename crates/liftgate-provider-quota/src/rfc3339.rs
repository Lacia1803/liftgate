//! Minimal RFC 3339 timestamp parser (`2026-12-03T12:31:37Z`, `…T17:33:23.896707+00:00`).

/// Parses an RFC 3339 timestamp into unix milliseconds; `None` for malformed or pre-1970 input.
pub(crate) fn parse_unix_ms(raw: &str) -> Option<u64> {
    let s = raw.trim();
    let num = |from: usize, to: usize| -> Option<i64> {
        let part = s.get(from..to)?;
        if part.bytes().all(|b| b.is_ascii_digit()) {
            part.parse().ok()
        } else {
            None
        }
    };
    let separators_ok = s.get(4..5) == Some("-")
        && s.get(7..8) == Some("-")
        && matches!(s.get(10..11), Some("T" | "t" | " "))
        && s.get(13..14) == Some(":")
        && s.get(16..17) == Some(":");
    if !separators_ok {
        return None;
    }
    let (year, month, day) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    let (hour, minute, second) = (num(11, 13)?, num(14, 16)?, num(17, 19)?);
    if !(1..=12).contains(&month)
        || !(1..=days_in_month(year, month)).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }

    let mut rest = s.get(19..)?;
    let mut millis = 0_i64;
    if let Some(frac) = rest.strip_prefix('.') {
        let digits = frac.bytes().take_while(u8::is_ascii_digit).count();
        let (frac_digits, tail) = frac.split_at_checked(digits)?;
        if frac_digits.is_empty() {
            return None;
        }
        millis = frac_digits
            .bytes()
            .chain(std::iter::repeat(b'0'))
            .take(3)
            .fold(0, |acc, b| acc * 10 + i64::from(b - b'0'));
        rest = tail;
    }

    let offset_secs = match rest {
        "Z" | "z" => 0,
        _ => {
            let (sign, hm) = match rest.split_at_checked(1)? {
                ("+", hm) => (1, hm),
                ("-", hm) => (-1, hm),
                _ => return None,
            };
            let (h, m) = hm.split_once(':')?;
            let two_digits =
                |part: &str| part.len() == 2 && part.bytes().all(|b| b.is_ascii_digit());
            if !two_digits(h) || !two_digits(m) {
                return None;
            }
            let (h, m): (i64, i64) = (h.parse().ok()?, m.parse().ok()?);
            if h > 23 || m > 59 {
                return None;
            }
            sign * (h * 3600 + m * 60)
        }
    };

    let secs = days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second
        - offset_secs;
    u64::try_from(secs.checked_mul(1000)?.checked_add(millis)?).ok()
}

/// Length of `month` (`1..=12`) in the proleptic Gregorian calendar.
const fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's algorithm).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::parse_unix_ms;

    #[test]
    fn parses_utc_offsets_and_fractions() {
        assert_eq!(parse_unix_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_unix_ms("2026-12-03T12:31:37Z"),
            Some(1_796_301_097_000)
        );
        assert_eq!(
            parse_unix_ms("2026-11-29T17:33:23.896707+00:00"),
            Some(1_795_973_603_896)
        );
        assert_eq!(
            parse_unix_ms("2026-11-30T01:33:23+08:00"),
            parse_unix_ms("2026-11-29T17:33:23Z")
        );
        assert_eq!(parse_unix_ms("2000-02-29T00:00:00Z"), Some(951_782_400_000));
    }

    #[test]
    fn rejects_malformed_input() {
        for bad in [
            "",
            "2026-12-03",
            "2026-13-01T00:00:00Z",
            "2026-12-03T12:31:37",
            "1969-12-31T23:59:59Z",
            "2026-12-03T12:31:37.Z",
            // Days the month does not have are never rolled into the next one.
            "2026-02-29T00:00:00Z",
            "2026-02-31T00:00:00Z",
            "2026-04-31T00:00:00Z",
            "1900-02-29T00:00:00Z",
            // Offsets are two unsigned decimal digits each.
            "2026-12-03T12:31:37++1:00",
            "2026-12-03T12:31:37+-1:00",
            "2026-12-03T12:31:37+01:+0",
        ] {
            assert_eq!(parse_unix_ms(bad), None, "{bad}");
        }
    }
}
