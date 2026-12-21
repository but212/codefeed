//! Pure JSON metadata extraction for remote repository responses.

use crate::core::error::DomainError;
use crate::core::source::GitRef;

fn trim_json_whitespace_start(input: &str) -> &str {
    input.trim_start_matches([' ', '\t', '\r', '\n'])
}

/// Extracts and validates the top-level `"default_branch"` string from a repository JSON response.
///
/// # Errors
///
/// Returns [`DomainError::InvalidMetadata`] if `bytes` is not a valid UTF-8 JSON object,
/// lacks a unique top-level string `"default_branch"`, or its value is not a valid [`GitRef`].
pub(crate) fn parse_default_branch(bytes: &[u8]) -> Result<GitRef, DomainError> {
    let invalid = || DomainError::invalid_metadata("invalid repository metadata JSON");
    let text = std::str::from_utf8(bytes).map_err(|_| invalid())?;
    let mut rest = trim_json_whitespace_start(text);
    rest = trim_json_whitespace_start(rest.strip_prefix('{').ok_or_else(invalid)?);
    if rest.starts_with('}') {
        return Err(DomainError::invalid_metadata(
            "missing default_branch in repository metadata",
        ));
    }

    let mut found: Option<GitRef> = None;
    loop {
        let (key, after_key) = parse_json_string(rest).ok_or_else(invalid)?;
        rest = trim_json_whitespace_start(
            trim_json_whitespace_start(after_key)
                .strip_prefix(':')
                .ok_or_else(invalid)?,
        );

        if key == "default_branch" {
            if found.is_some() {
                return Err(invalid());
            }
            let (branch, after_val) = parse_json_string(rest).ok_or_else(invalid)?;
            found = Some(GitRef::new(branch).map_err(|_| {
                DomainError::invalid_metadata("invalid default_branch in repository metadata")
            })?);
            rest = trim_json_whitespace_start(after_val);
        } else {
            rest = trim_json_whitespace_start(skip_json_value(rest).ok_or_else(invalid)?);
        }

        if let Some(next) = rest.strip_prefix(',') {
            rest = trim_json_whitespace_start(next);
        } else if let Some(after_obj) = rest.strip_prefix('}') {
            if !trim_json_whitespace_start(after_obj).is_empty() {
                return Err(invalid());
            }
            return found.ok_or_else(|| {
                DomainError::invalid_metadata("missing default_branch in repository metadata")
            });
        } else {
            return Err(invalid());
        }
    }
}

fn parse_json_string(input: &str) -> Option<(String, &str)> {
    let mut out = String::new();
    let rest = scan_json_string(input, Some(&mut out))?;
    Some((out, rest))
}

/// Validates and skips a JSON string without decoding its value, returning the slice after it.
fn skip_json_string(input: &str) -> Option<&str> {
    scan_json_string(input, None)
}

/// Scans a JSON string, validating escapes, surrogate pairs, and control characters.
/// When `out` is `Some`, appends the decoded UTF-8 text; when `None`, skips without allocating.
fn scan_json_string<'a>(input: &'a str, mut out: Option<&mut String>) -> Option<&'a str> {
    let mut chars = input.strip_prefix('"')?.char_indices();
    while let Some((idx, ch)) = chars.next() {
        match ch {
            '"' => return Some(&input[1 + idx + 1..]),
            '\\' => {
                let (_, esc) = chars.next()?;
                let decoded = match esc {
                    '"' | '\\' | '/' => esc,
                    'b' => '\u{0008}',
                    'f' => '\u{000C}',
                    'n' => '\n',
                    'r' => '\r',
                    't' => '\t',
                    'u' => {
                        let code = parse_hex_u16(&mut chars)?;
                        let code_point = if (0xD800..=0xDBFF).contains(&code) {
                            let (_, b) = chars.next()?;
                            let (_, u) = chars.next()?;
                            if b != '\\' || u != 'u' {
                                return None;
                            }
                            let low = parse_hex_u16(&mut chars)?;
                            if !(0xDC00..=0xDFFF).contains(&low) {
                                return None;
                            }
                            0x1_0000
                                + (((u32::from(code) - 0xD800) << 10) | (u32::from(low) - 0xDC00))
                        } else {
                            u32::from(code)
                        };
                        char::from_u32(code_point)?
                    }
                    _ => return None,
                };
                if let Some(buf) = out.as_deref_mut() {
                    buf.push(decoded);
                }
            }
            c if (c as u32) < 0x20 => return None,
            c => {
                if let Some(buf) = out.as_deref_mut() {
                    buf.push(c);
                }
            }
        }
    }
    None
}

fn parse_hex_u16(chars: &mut std::str::CharIndices<'_>) -> Option<u16> {
    let mut val = 0_u16;
    for _ in 0..4 {
        let (_, ch) = chars.next()?;
        let digit = ch.to_digit(16)?;
        // `to_digit(16)` yields 0..=15, which always fits in `u16`.
        val = (val << 4) | digit as u16;
    }
    Some(val)
}

#[derive(Clone, Copy)]
enum Container {
    Object,
    Array,
}

fn skip_object_key(input: &str) -> Option<&str> {
    trim_json_whitespace_start(skip_json_string(input)?).strip_prefix(':')
}

fn skip_json_value(input: &str) -> Option<&str> {
    let mut rest = input;
    let mut stack = Vec::new();
    'value: loop {
        rest = trim_json_whitespace_start(rest);
        match rest.as_bytes().first()? {
            b'"' => {
                rest = skip_json_string(rest)?;
            }
            b'{' => {
                rest = trim_json_whitespace_start(&rest[1..]);
                if let Some(after) = rest.strip_prefix('}') {
                    rest = after;
                } else {
                    rest = skip_object_key(rest)?;
                    stack.push(Container::Object);
                    continue 'value;
                }
            }
            b'[' => {
                rest = trim_json_whitespace_start(&rest[1..]);
                if let Some(after) = rest.strip_prefix(']') {
                    rest = after;
                } else {
                    stack.push(Container::Array);
                    continue 'value;
                }
            }
            _ => {
                let end = rest
                    .find([',', '}', ']', ' ', '\t', '\r', '\n'])
                    .unwrap_or(rest.len());
                let token = &rest[..end];
                if !(matches!(token, "true" | "false" | "null") || is_json_number(token)) {
                    return None;
                }
                rest = &rest[end..];
            }
        }
        loop {
            let Some(&container) = stack.last() else {
                return Some(rest);
            };
            rest = trim_json_whitespace_start(rest);
            match (container, rest.as_bytes().first()?) {
                (Container::Object, b',') => {
                    rest = skip_object_key(trim_json_whitespace_start(&rest[1..]))?;
                    continue 'value;
                }
                (Container::Array, b',') => {
                    rest = &rest[1..];
                    continue 'value;
                }
                (Container::Object, b'}') | (Container::Array, b']') => {
                    stack.pop();
                    rest = &rest[1..];
                }
                _ => return None,
            }
        }
    }
}

fn consume_digits(bytes: &[u8], mut i: usize) -> usize {
    while bytes.get(i).is_some_and(u8::is_ascii_digit) {
        i += 1;
    }
    i
}

fn is_json_number(token: &str) -> bool {
    let bytes = token.as_bytes();
    let mut i = 0;
    if bytes.get(i) == Some(&b'-') {
        i += 1;
    }
    match bytes.get(i) {
        Some(b'0') => i += 1,
        Some(b'1'..=b'9') => i = consume_digits(bytes, i + 1),
        _ => return false,
    }
    if bytes.get(i) == Some(&b'.') {
        i += 1;
        if !bytes.get(i).is_some_and(u8::is_ascii_digit) {
            return false;
        }
        i = consume_digits(bytes, i);
    }
    if matches!(bytes.get(i), Some(b'e' | b'E')) {
        i += 1;
        if matches!(bytes.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        if !bytes.get(i).is_some_and(u8::is_ascii_digit) {
            return false;
        }
        i = consume_digits(bytes, i);
    }
    i == bytes.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_codeberg_default_branch_from_repository_json() {
        assert_eq!(
            &*parse_default_branch(
                br#"{"id":1,"flag":true,"empty":null,"ratio":-0.5e+2,"default_branch":"main"}"#
            )
            .unwrap(),
            "main"
        );
        assert_eq!(
            &*parse_default_branch(
                br#"{"nested":{"default_branch":"ignored","arr":[1,{"k":"}"}]},"default_branch":"trunk\/v1"}"#
            )
            .unwrap(),
            "trunk/v1"
        );
        assert_eq!(
            &*parse_default_branch(br#"{"default_branch":"rel\u002Fv2"}"#).unwrap(),
            "rel/v2"
        );
        for bad in [
            b"" as &[u8],
            b"{}",
            br#"{"nested":{"default_branch":"main"}}"#,
            br#"{"default_branch":null}"#,
            br#"{"default_branch":""}"#,
            br#"{"default_branch":".."}"#,
            br#"{"default_branch":"main""#,
            br#"{"a":{],"default_branch":"main"}"#,
            br#"{"a":garbage,"default_branch":"main"}"#,
            br#"{"a":01,"default_branch":"main"}"#,
            br#"{"a":1.,"default_branch":"main"}"#,
            br#"{"a":{"b":garbage},"default_branch":"main"}"#,
            br#"{"a":[01],"default_branch":"main"}"#,
            br#"{"a":{{}},"default_branch":"main"}"#,
            br#"{"a":[1,],"default_branch":"main"}"#,
            br#"{"a":{"b":1,},"default_branch":"main"}"#,
            br#"{"a":{"b" 1},"default_branch":"main"}"#,
            b"{\"default_branch\":\x0c\"main\"}",
            br#"{"default_branch":"main","default_branch":"other"}"#,
        ] {
            assert!(
                matches!(
                    parse_default_branch(bad),
                    Err(DomainError::InvalidMetadata(_))
                ),
                "expected invalid metadata for: {}",
                String::from_utf8_lossy(bad)
            );
        }
    }
}
