//! Go-compatible duration parser (e.g. `15s`, `500ms`, `1m30s`, `2h`).

use std::time::Duration;

/// Parses a positive Go-style duration string such as `15s`, `250ms`, `1m30s`.
pub fn parse_go_duration(input: &str) -> Result<Duration, String> {
    let s = input.trim();
    if s.is_empty() {
        return Err("empty duration".into());
    }
    if s == "0" {
        return Ok(Duration::ZERO);
    }
    if s.starts_with('-') {
        return Err(format!("negative duration not allowed: {s}"));
    }
    let s = s.strip_prefix('+').unwrap_or(s);
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut total_nanos: u128 = 0;
    let mut saw_part = false;

    while i < bytes.len() {
        saw_part = true;
        let num_start = i;
        while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
            i += 1;
        }
        if i == num_start {
            return Err(format!("invalid duration {input:?}"));
        }
        let val: f64 = s[num_start..i]
            .parse()
            .map_err(|_| format!("invalid number in duration {input:?}"))?;
        if !val.is_finite() || val < 0.0 {
            return Err(format!("invalid number in duration {input:?}"));
        }

        let unit_start = i;
        while i < bytes.len() && !bytes[i].is_ascii_digit() && bytes[i] != b'.' {
            i += 1;
        }
        let unit = &s[unit_start..i];
        let mult_nanos: f64 = match unit {
            "ns" => 1.0,
            "us" | "µs" | "μs" => 1_000.0,
            "ms" => 1_000_000.0,
            "s" => 1_000_000_000.0,
            "m" => 60.0 * 1_000_000_000.0,
            "h" => 3600.0 * 1_000_000_000.0,
            _ => return Err(format!("unknown unit {unit:?} in duration {input:?}")),
        };
        let part = val * mult_nanos;
        if !part.is_finite() || part > (u128::MAX as f64) {
            return Err(format!("duration overflow: {input:?}"));
        }
        total_nanos = total_nanos
            .checked_add(part.round() as u128)
            .ok_or_else(|| format!("duration overflow: {input:?}"))?;
    }

    if !saw_part {
        return Err(format!("invalid duration {input:?}"));
    }
    let secs = (total_nanos / 1_000_000_000) as u64;
    let nanos = (total_nanos % 1_000_000_000) as u32;
    Ok(Duration::new(secs, nanos))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_go_durations() {
        assert_eq!(parse_go_duration("15s").unwrap(), Duration::from_secs(15));
        assert_eq!(
            parse_go_duration("500ms").unwrap(),
            Duration::from_millis(500)
        );
        assert_eq!(parse_go_duration("1m30s").unwrap(), Duration::from_secs(90));
        assert_eq!(parse_go_duration("0").unwrap(), Duration::ZERO);
        assert!(parse_go_duration("-5s").is_err());
        assert!(parse_go_duration("abc").is_err());
    }
}
