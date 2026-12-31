//! Security filter for inline `theme_css` matching mhtml-server v0.1.2.

use std::fmt;

/// Maximum allowed inline CSS size (256 KiB).
pub const MAX_BYTES: usize = 262_144;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CssError {
    TooLarge(String),
    Forbidden(String),
}

impl fmt::Display for CssError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CssError::TooLarge(m) | CssError::Forbidden(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for CssError {}

/// Validates inline CSS against the security policy:
/// - size <= 256 KiB
/// - no `<` (raw or CSS-escape-decoded)
/// - no unclosed `/*` comments
/// - no `@import` (case-insensitive, across comments and escapes)
/// - no `expression(`
/// - `url(...)` allowed ONLY for `data:image/` URIs, with no backslash escapes
pub fn validate(css: &str) -> Result<(), CssError> {
    if css.len() > MAX_BYTES {
        return Err(CssError::TooLarge(format!(
            "inline CSS exceeds maximum size: {} bytes (limit {MAX_BYTES})",
            css.len()
        )));
    }
    if css.contains('<') {
        return Err(CssError::Forbidden(
            "inline CSS violates safety rules: '<' is not allowed".into(),
        ));
    }

    let no_comments = strip_comments(css)
        .map_err(|e| CssError::Forbidden(format!("inline CSS violates safety rules: {e}")))?;

    let decoded = decode_css_escapes(&no_comments);
    if decoded.contains('<') {
        return Err(CssError::Forbidden(
            "inline CSS violates safety rules: escaped '<' is not allowed".into(),
        ));
    }

    let lower_decoded = decoded.to_ascii_lowercase();
    if lower_decoded.contains("@import") {
        return Err(CssError::Forbidden(
            "inline CSS violates safety rules: '@import' is not allowed".into(),
        ));
    }
    if contains_func_call(&lower_decoded, "expression") {
        return Err(CssError::Forbidden(
            "inline CSS violates safety rules: 'expression()' is not allowed".into(),
        ));
    }

    check_url_calls(&no_comments, &decoded)?;
    Ok(())
}

fn strip_comments(s: &str) -> Result<String, &'static str> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            let rest = &s[i + 2..];
            let Some(end) = rest.find("*/") else {
                return Err("unclosed CSS comment");
            };
            i = i + 2 + end + 2;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    Ok(String::from_utf8(out).expect("valid UTF-8"))
}

fn decode_css_escapes(s: &str) -> String {
    if !s.contains('\\') {
        return s.to_string();
    }
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'\\' || i + 1 >= bytes.len() {
            let ch = s[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        let j = i + 1;
        let mut hex_end = j;
        while hex_end < bytes.len() && hex_end - j < 6 && bytes[hex_end].is_ascii_hexdigit() {
            hex_end += 1;
        }
        if hex_end > j {
            let cp = u32::from_str_radix(&s[j..hex_end], 16).ok();
            match cp.and_then(|c| if c == 0 { None } else { char::from_u32(c) }) {
                Some(ch) => out.push(ch),
                None => out.push(char::REPLACEMENT_CHARACTER),
            }
            i = hex_end;
            if i < bytes.len() {
                if bytes[i] == b'\r' && i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                    i += 2;
                } else if matches!(bytes[i], b' ' | b'\t' | b'\n' | b'\r' | 0x0c) {
                    i += 1;
                }
            }
            continue;
        }
        if bytes[i + 1] == b'\n' {
            i += 2;
            continue;
        }
        if bytes[i + 1] == b'\r' {
            if i + 2 < bytes.len() && bytes[i + 2] == b'\n' {
                i += 3;
            } else {
                i += 2;
            }
            continue;
        }
        let ch = s[i + 1..].chars().next().unwrap();
        out.push(ch);
        i += 1 + ch.len_utf8();
    }
    out
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn contains_func_call(lower: &str, name: &str) -> bool {
    let target = format!("{name}(");
    let bytes = lower.as_bytes();
    let mut idx = 0;
    while let Some(pos) = lower[idx..].find(&target) {
        let abs = idx + pos;
        if abs == 0 || !is_ident_char(bytes[abs - 1]) {
            return true;
        }
        idx = abs + 1;
    }
    false
}

fn count_url_calls(lower: &str) -> usize {
    let bytes = lower.as_bytes();
    let mut count = 0;
    let mut idx = 0;
    while let Some(pos) = lower[idx..].find("url(") {
        let abs = idx + pos;
        if abs == 0 || !is_ident_char(bytes[abs - 1]) {
            count += 1;
        }
        idx = abs + 4;
    }
    count
}

fn find_url_close(s: &str, start: usize) -> Result<usize, &'static str> {
    let bytes = s.as_bytes();
    let mut quote: u8 = 0;
    for (i, &c) in bytes.iter().enumerate().skip(start) {
        if quote != 0 {
            if c == quote {
                quote = 0;
            }
            continue;
        }
        if c == b'"' || c == b'\'' {
            quote = c;
            continue;
        }
        if c == b')' {
            return Ok(i);
        }
    }
    Err("unclosed 'url('")
}

fn check_url_calls(no_comments: &str, decoded: &str) -> Result<(), CssError> {
    let lower_raw = no_comments.to_ascii_lowercase();
    let raw_count = count_url_calls(&lower_raw);
    let decoded_count = count_url_calls(&decoded.to_ascii_lowercase());
    if decoded_count > raw_count {
        return Err(CssError::Forbidden(
            "inline CSS violates safety rules: backslash escapes in 'url()' are not allowed".into(),
        ));
    }

    let bytes = lower_raw.as_bytes();
    let mut idx = 0;
    while let Some(pos) = lower_raw[idx..].find("url(") {
        let abs = idx + pos;
        if abs > 0 && is_ident_char(bytes[abs - 1]) {
            idx = abs + 4;
            continue;
        }
        let arg_start = abs + 4;
        let arg_end = find_url_close(no_comments, arg_start)
            .map_err(|e| CssError::Forbidden(format!("inline CSS violates safety rules: {e}")))?;
        let raw_arg = &no_comments[arg_start..arg_end];
        if raw_arg.contains('\\') {
            return Err(CssError::Forbidden(
                "inline CSS violates safety rules: backslash escapes inside 'url()' are not allowed"
                    .into(),
            ));
        }
        let mut target = raw_arg.trim();
        if target.len() >= 2
            && ((target.starts_with('"') && target.ends_with('"'))
                || (target.starts_with('\'') && target.ends_with('\'')))
        {
            target = target[1..target.len() - 1].trim();
        }
        if !target.to_ascii_lowercase().starts_with("data:image/") {
            return Err(CssError::Forbidden(
                "inline CSS violates safety rules: 'url()' only allows 'data:image/' URIs".into(),
            ));
        }
        idx = arg_end + 1;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_safe_css_and_data_image_url() {
        assert!(validate("body { color: #111; }").is_ok());
        assert!(validate("div { background: url('data:image/png;base64,AAAA'); }").is_ok());
        assert!(validate("/* ok */ h1 { font-size: 2rem; }").is_ok());
    }

    #[test]
    fn rejects_unsafe_constructs() {
        assert!(matches!(
            validate("a{}</style>"),
            Err(CssError::Forbidden(_))
        ));
        assert!(matches!(validate(r"a{\3c }"), Err(CssError::Forbidden(_))));
        assert!(matches!(
            validate("@import url(a.css);"),
            Err(CssError::Forbidden(_))
        ));
        assert!(matches!(
            validate("@im/**/port 'a.css';"),
            Err(CssError::Forbidden(_))
        ));
        assert!(matches!(
            validate("a{width:expression(1)}"),
            Err(CssError::Forbidden(_))
        ));
        assert!(matches!(
            validate("a{background:url(https://x/y)}"),
            Err(CssError::Forbidden(_))
        ));
        assert!(matches!(
            validate(r"a{background:\75 rl(https://x)}"),
            Err(CssError::Forbidden(_))
        ));
        assert!(matches!(
            validate(&"a".repeat(MAX_BYTES + 1)),
            Err(CssError::TooLarge(_))
        ));
    }
}
